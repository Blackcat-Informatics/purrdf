// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Versioned BM25F profiles and corpus-bound prepared scoring.
//!
//! All products and quotients truncate toward zero at twelve decimal places.
//! Field frequencies are normalized and weighted before one saturation. The
//! single-field profile uses exactly the same operations. See `RANKING.md` for
//! the arithmetic, bound proof, and independent conformance reference.

use crate::data_refusal::DataRefusal;
use crate::query_workspace::{QueryString, admitted, arithmetic_error, data_error, query_error};
use purrdf_core::{FastSet, SmallVec, TermValue};
use purrdf_hash::frame::frame_le;
use purrdf_sparql_eval::{AdmittedVec, NativeDiagnosticKind, WorkspaceCapability};

use crate::fixed::{SCALE, Scaled};
use crate::{B, FINGERPRINT_BYTES, Fixed, K1, SCALE_DIGITS, TextError};
use purrdf_xsd::wide::mul_div;

/// The arithmetic and query aggregation contract, independent of field choices.
pub const RANKING_PROFILE_ID: &str = "purrdf-bm25f-fixed-v2";
/// Revision of the complete ranking law, including intermediate rounding.
pub const RANKING_PROFILE_VERSION: u32 = 2;
/// Corpus construction used by the in-memory index: documents are
/// `(graph, subject, language)`, partitions are `(graph, language)`, direction
/// is merged, and zero-token documents are excluded. External stores provide
/// their own already-partitioned counts to the pure prepared scorer.
pub const INDEX_CORPUS_PROFILE_ID: &str = "purrdf-text-corpus-graph-language-v1";

/// Inline capacity is an allocation choice, never a field-count limit.
pub(crate) type FieldInputs = FieldBuffer<FieldInput>;

/// The shared small-vector's inline fields and original spill grant.
pub(crate) struct FieldBuffer<T> {
    values: SmallVec<[T; 16]>,
    allocation: Option<purrdf_sparql_eval::WorkspaceAllocation>,
}
impl<T: Copy + Default> FieldBuffer<T> {
    pub(crate) fn new(len: usize, workspace: &WorkspaceCapability) -> Result<Self, TextError> {
        let mut output = Self {
            values: SmallVec::new(),
            allocation: None,
        };
        if len > output.values.capacity() {
            let bytes = core::alloc::Layout::array::<T>(len)
                .map_err(|_| crate::query_workspace::overflow())?
                .size();
            output.allocation = Some(admitted(
                workspace
                    .charge(u64::try_from(bytes).map_err(|_| crate::query_workspace::overflow())?),
            )?);
            output.values.try_reserve_exact(len).map_err(|_| {
                TextError::Capacity(crate::query_workspace::CapacityFailure::Allocator {
                    construct: "TEXT field input spill",
                })
            })?;
        }
        output.values.resize(len, T::default());
        Ok(output)
    }
}
impl<T> core::ops::Deref for FieldBuffer<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.values
    }
}
impl<T> core::ops::DerefMut for FieldBuffer<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.values
    }
}

/// A certified inclusive raw-score bound for one prepared query and corpus.
///
/// Constructed from the actual prepared IDFs and the saturation law, including
/// every truncation. It has no global score ceiling or reserved host tie bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScoreBound {
    maximum: Fixed,
    profile: [u8; FINGERPRINT_BYTES],
}

impl ScoreBound {
    /// Every score under this prepared query is in `[0, maximum]`.
    pub const fn maximum(self) -> Fixed {
        self.maximum
    }

    /// Significant bits of the certified maximum's nonnegative raw integer.
    pub const fn bits(self) -> u32 {
        128 - self.maximum.into_raw().unsigned_abs().leading_zeros()
    }

    /// The complete ranking law and caller field choices this bound certifies.
    pub const fn profile_fingerprint(self) -> [u8; FINGERPRINT_BYTES] {
        self.profile
    }

    /// Check the exact interval, rather than admitting every value of its width.
    ///
    /// # Errors
    /// Returns [`TextError::Domain`] for a negative or uncertified score.
    pub fn validate(self, score: Fixed) -> Result<Fixed, TextError> {
        self.validate_with(score, None)
    }
    pub(crate) fn validate_with(
        self,
        score: Fixed,
        workspace: Option<&WorkspaceCapability>,
    ) -> Result<Fixed, TextError> {
        if !(Fixed::ZERO..=self.maximum).contains(&score) {
            return Err(arithmetic_error(
                crate::arithmetic::ArithmeticRefusal::ScoreOutsideBound {
                    score: score.into_raw(),
                    maximum: self.maximum.into_raw(),
                },
                workspace,
            ));
        }
        Ok(score)
    }
}

/// A pure scorer's value and its original query/corpus certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoundedScore {
    /// Exact twelve-fractional-digit value.
    pub value: Fixed,
    /// Inclusive certified bound, suitable for a caller's key-width decision.
    pub bound: ScoreBound,
}

/// One field's named, immutable scoring parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankingField {
    /// Caller-chosen name; identity-bearing, never an ontology IRI.
    name: String,
    /// Weight applied after length normalization.
    weight: Fixed,
    /// Length normalization coefficient in the closed interval `[0, 1]`.
    b: Fixed,
}

impl RankingField {
    /// Validate a nonempty name, nonnegative weight, and `0 <= b <= 1`.
    ///
    /// # Errors
    /// Returns [`TextError::Config`] for invalid parameters.
    pub fn new(name: impl Into<String>, weight: Fixed, b: Fixed) -> Result<Self, TextError> {
        let name = name.into();
        if name.is_empty() || weight < Fixed::ZERO {
            return Err(
                crate::configuration::ConfigurationRefusal::FieldNameOrWeight {
                    name,
                    weight: weight.into_raw(),
                }
                .into_error(),
            );
        }
        if !(Fixed::ZERO..=Fixed::ONE).contains(&b) {
            return Err(
                crate::configuration::ConfigurationRefusal::FieldNormalization { b: b.into_raw() }
                    .into_error(),
            );
        }
        Ok(Self { name, weight, b })
    }

    /// The field's identity-bearing name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The field's exact weight.
    pub const fn weight(&self) -> Fixed {
        self.weight
    }
    /// The field's length normalization coefficient.
    pub const fn b(&self) -> Fixed {
        self.b
    }
}

/// A validated ranking law, separate from tokenization and stored postings.
///
/// Every selected predicate must have a mapping or use the explicitly declared
/// unclassified field. Field order is identity-bearing. Mapping order is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankingProfile {
    /// Fields, in scoring order.
    fields: Vec<RankingField>,
    /// Sorted predicate-to-field assignments.
    mappings: Vec<(TermValue, usize)>,
    /// Explicit destination for otherwise unmapped predicates.
    unclassified: Option<usize>,
    /// Normalize each field over its declared carriers rather than all documents.
    field_populations: bool,
    /// Digest of the complete canonical profile description.
    fingerprint: [u8; FINGERPRINT_BYTES],
}

impl RankingProfile {
    /// Construct a complete profile from explicit fields and predicate routing.
    ///
    /// # Errors
    /// Refuses zero fields, repeated field names or
    /// predicates, non-IRI predicates, and references to absent fields.
    pub fn new(
        fields: Vec<RankingField>,
        mut mappings: Vec<(TermValue, usize)>,
        unclassified: Option<usize>,
    ) -> Result<Self, TextError> {
        if fields.is_empty() {
            return Err(crate::configuration::ConfigurationRefusal::NoFields.into_error());
        }
        let mut names = FastSet::default();
        for field in &fields {
            if !names.insert(field.name.as_str()) {
                return Err(crate::configuration::ConfigurationRefusal::DuplicateField {
                    name: field.name.clone(),
                }
                .into_error());
            }
        }
        if let Some(field) = unclassified.filter(|&field| field >= fields.len()) {
            return Err(
                crate::configuration::ConfigurationRefusal::UnclassifiedField {
                    field,
                    fields: fields.len(),
                }
                .into_error(),
            );
        }
        mappings.sort_by(|left, right| left.0.cmp(&right.0));
        for (at, (predicate, field)) in mappings.iter().enumerate() {
            validate_predicate(predicate)?;
            if *field >= fields.len() {
                return Err(crate::configuration::ConfigurationRefusal::MappingField {
                    predicate: predicate.clone(),
                    field: *field,
                    fields: fields.len(),
                }
                .into_error());
            }
            if at > 0 && mappings[at - 1].0 == *predicate {
                return Err(
                    crate::configuration::ConfigurationRefusal::DuplicateMapping {
                        predicate: predicate.clone(),
                    }
                    .into_error(),
                );
            }
        }
        let mut profile = Self {
            fields,
            mappings,
            unclassified,
            field_populations: false,
            fingerprint: [0; FINGERPRINT_BYTES],
        };
        profile.fingerprint =
            *purrdf_hash::blake3::hash(&profile.canonical_description()).as_bytes();
        Ok(profile)
    }

    /// The explicit single-field law: every selected predicate is unclassified
    /// text with weight one and `b = 0.75`. No vocabulary is supplied or invented.
    pub fn single_field() -> Self {
        Self::new(
            vec![RankingField::new("text", Fixed::ONE, B).expect("fixed valid parameters")],
            Vec::new(),
            Some(0),
        )
        .expect("one valid field with explicit unclassified routing")
    }

    /// Fields in the order consumed by prepared scoring inputs.
    pub fn fields(&self) -> &[RankingField] {
        &self.fields
    }
    /// Predicate assignments in canonical predicate order.
    pub fn mappings(&self) -> &[(TermValue, usize)] {
        &self.mappings
    }
    /// Explicit unclassified field, if declared.
    pub const fn unclassified(&self) -> Option<usize> {
        self.unclassified
    }
    /// Select length normalization over documents carrying each field.
    ///
    /// This changes the ranking fingerprint. Corpus preparation must supply
    /// the populations explicitly through [`PreparedCorpus::with_field_populations`].
    #[must_use]
    pub fn with_field_populations(mut self) -> Self {
        self.field_populations = true;
        self.fingerprint = *purrdf_hash::blake3::hash(&self.canonical_description()).as_bytes();
        self
    }

    /// Whether each field uses its own carrier population for normalization.
    pub const fn uses_field_populations(&self) -> bool {
        self.field_populations
    }
    /// Identity of the complete ranking law and all caller choices.
    pub const fn fingerprint(&self) -> [u8; FINGERPRINT_BYTES] {
        self.fingerprint
    }

    /// Resolve one selected predicate under this profile.
    ///
    /// # Errors
    /// An unmapped predicate without an explicit unclassified class is refused.
    pub fn field_for(&self, predicate: &TermValue) -> Result<usize, TextError> {
        validate_predicate(predicate)?;
        self.mappings
            .binary_search_by(|(iri, _)| iri.cmp(predicate))
            .ok()
            .map(|at| self.mappings[at].1)
            .or(self.unclassified)
            .ok_or_else(|| {
                crate::configuration::ConfigurationRefusal::UnmappedPredicate {
                    predicate: predicate.clone(),
                }
                .into_error()
            })
    }

    /// Canonical, length-framed bytes used to identify the profile.
    pub fn canonical_description(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut text = |value: &str| frame_le(&mut bytes, value.as_bytes());
        text(RANKING_PROFILE_ID);
        text(INDEX_CORPUS_PROFILE_ID);
        text(if self.field_populations {
            "integer-ln-18-digits-20-terms;truncate-each-operation;relative=length*field_documents/total;distinct-query-terms-sorted;field-sum-then-saturate;exact-integer-intermediates;bound=sum(floor(idf*(k1+1)))"
        } else {
            "integer-ln-18-digits-20-terms;truncate-each-operation;relative=length*N/total;distinct-query-terms-sorted;field-sum-then-saturate;exact-integer-intermediates;bound=sum(floor(idf*(k1+1)))"
        });
        for number in [
            i128::from(RANKING_PROFILE_VERSION),
            i128::from(SCALE_DIGITS),
            K1.into_raw(),
            self.fields.len() as i128,
        ] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        for field in &self.fields {
            frame_le(&mut bytes, field.name.as_bytes());
            bytes.extend_from_slice(&field.weight.into_raw().to_le_bytes());
            bytes.extend_from_slice(&field.b.into_raw().to_le_bytes());
        }
        bytes.extend_from_slice(&(self.mappings.len() as u64).to_le_bytes());
        for (predicate, field) in &self.mappings {
            let TermValue::Iri(iri) = predicate else {
                unreachable!("validated IRI mapping")
            };
            frame_le(&mut bytes, iri.as_bytes());
            bytes.extend_from_slice(&(*field as u64).to_le_bytes());
        }
        bytes.extend_from_slice(
            &self
                .unclassified
                .map_or(u64::MAX, |field| field as u64)
                .to_le_bytes(),
        );
        bytes
    }
}

/// Exact document facts for one field. These are validated even when the
/// frequency or weight is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FieldInput {
    /// Occurrences of this query term in the field.
    pub term_frequency: u64,
    /// Total analyzed tokens in the field.
    pub length: u64,
}

/// Raw extrema over actual posting records in one field. Providers retain these
/// facts with their posting blocks; they contain no cached corpus normalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldEnvelope {
    /// Largest term frequency.
    pub maximum_frequency: u64,
    /// Smallest field length (including zero).
    pub minimum_length: u64,
    /// Largest field length.
    pub maximum_length: u64,
    /// Smallest positive field length, if present.
    pub minimum_positive_length: Option<u64>,
    /// Smallest length among positive-frequency records, if present.
    pub minimum_active_length: Option<u64>,
    /// Every actual record assembled successfully and had frequency <= length.
    pub consistent: bool,
}
impl Default for FieldEnvelope {
    fn default() -> Self {
        Self {
            maximum_frequency: 0,
            minimum_length: u64::MAX,
            maximum_length: 0,
            minimum_positive_length: None,
            minimum_active_length: None,
            consistent: true,
        }
    }
}
impl FieldEnvelope {
    /// Include one actual record, preserving independent extrema.
    pub fn include(&mut self, input: FieldInput) {
        self.maximum_frequency = self.maximum_frequency.max(input.term_frequency);
        self.minimum_length = self.minimum_length.min(input.length);
        self.maximum_length = self.maximum_length.max(input.length);
        if input.length != 0 {
            self.minimum_positive_length = Some(
                self.minimum_positive_length
                    .map_or(input.length, |old| old.min(input.length)),
            );
        }
        if input.term_frequency != 0 {
            self.minimum_active_length = Some(
                self.minimum_active_length
                    .map_or(input.length, |old| old.min(input.length)),
            );
        }
        self.consistent &= input.term_frequency <= input.length;
    }
    /// Combine disjoint retained ranges without combining their extrema into a document.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let minimum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self {
            maximum_frequency: self.maximum_frequency.max(other.maximum_frequency),
            minimum_length: self.minimum_length.min(other.minimum_length),
            maximum_length: self.maximum_length.max(other.maximum_length),
            minimum_positive_length: minimum(
                self.minimum_positive_length,
                other.minimum_positive_length,
            ),
            minimum_active_length: minimum(self.minimum_active_length, other.minimum_active_length),
            consistent: self.consistent && other.consistent,
        }
    }
}

/// A successful-score upper bound and the separate required-validation proof.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RangeBound {
    pub(crate) upper: Fixed,
    pub(crate) certified: bool,
}

/// Validated corpus statistics and their ranking profile.
///
/// Totals use `u128`: a u64 population times a u64 field length fits exactly.
/// Exact totals avoid rounding a sparse field's
/// average to zero. No caller-supplied cached IDF can enter this type.
#[derive(Debug)]
pub struct PreparedCorpus<'p> {
    /// Immutable law held for the lifetime of prepared queries.
    profile: &'p RankingProfile,
    /// Corpus population.
    documents: u64,
    /// Field token totals, in profile order.
    totals: AdmittedVec<u128>,
    /// Explicit carrier counts in field order; empty under the dense law.
    populations: AdmittedVec<u64>,
}

impl<'p> PreparedCorpus<'p> {
    /// Validate population and exact field totals once per corpus.
    ///
    /// # Errors
    /// Refuses a mismatching field count or a field total exceeding the
    /// representable `documents * u64::MAX`, including nonzero empty-corpus totals.
    pub fn new(
        profile: &'p RankingProfile,
        documents: u64,
        totals: &[u128],
    ) -> Result<Self, TextError> {
        if profile.uses_field_populations() {
            return Err(DataRefusal::FieldPopulationsRequired.into_error());
        }
        Self::validate(profile, documents, totals, &[])
    }

    /// Validate exact field totals and the number of documents carrying each field.
    ///
    /// The profile must select [`RankingProfile::with_field_populations`]. IDF
    /// remains corpus-wide; only length normalization uses these populations.
    /// A zero-token field may have a nonzero population. A nonzero total requires
    /// a nonzero population, and no population may exceed the corpus size.
    ///
    /// # Errors
    /// Refuses a dense profile, mismatching field counts, oversized populations,
    /// or a total exceeding the representable `field_documents * u64::MAX`.
    pub fn with_field_populations(
        profile: &'p RankingProfile,
        documents: u64,
        totals: &[u128],
        populations: &[u64],
    ) -> Result<Self, TextError> {
        if !profile.uses_field_populations() || populations.len() != profile.fields.len() {
            return Err(DataRefusal::FieldPopulationShape {
                populations_mode: profile.uses_field_populations(),
                fields: profile.fields.len(),
                populations: populations.len(),
            }
            .into_error());
        }
        Self::validate(profile, documents, totals, populations)
    }

    /// Shared corpus admission before either constructor publishes statistics.
    fn validate(
        profile: &'p RankingProfile,
        documents: u64,
        totals: &[u128],
        populations: &[u64],
    ) -> Result<Self, TextError> {
        Self::validate_owned(
            profile,
            documents,
            totals,
            populations,
            &WorkspaceCapability::default(),
        )
    }

    pub(crate) fn from_index_owned(
        profile: &'p RankingProfile,
        documents: u64,
        totals: &[u128],
        populations: &[u64],
        workspace: &WorkspaceCapability,
    ) -> Result<Self, TextError> {
        if profile.uses_field_populations() {
            if populations.len() != profile.fields.len() {
                return Err(query_error(
                    workspace,
                    NativeDiagnosticKind::Data,
                    DataRefusal::FieldPopulationShape {
                        populations_mode: true,
                        fields: profile.fields.len(),
                        populations: populations.len(),
                    },
                )?);
            }
            Self::validate_owned(profile, documents, totals, populations, workspace)
        } else {
            Self::validate_owned(profile, documents, totals, &[], workspace)
        }
    }

    fn validate_owned(
        profile: &'p RankingProfile,
        documents: u64,
        totals: &[u128],
        populations: &[u64],
        workspace: &WorkspaceCapability,
    ) -> Result<Self, TextError> {
        if totals.len() != profile.fields.len() {
            return Err(query_error(
                workspace,
                NativeDiagnosticKind::Data,
                DataRefusal::CorpusFieldCount {
                    fields: profile.fields.len(),
                    totals: totals.len(),
                },
            )?);
        }
        for (at, &total) in totals.iter().enumerate() {
            let population = populations.get(at).copied().unwrap_or(documents);
            if population > documents || total > u128::from(population) * u128::from(u64::MAX) {
                return Err(query_error(
                    workspace,
                    NativeDiagnosticKind::Data,
                    DataRefusal::CorpusFieldBound {
                        field: at,
                        documents,
                        population,
                        total,
                    },
                )?);
            }
        }
        let mut owned_totals = admitted(AdmittedVec::with_capacity(totals.len(), workspace))?;
        for &total in totals {
            admitted(owned_totals.push(total))?;
        }
        let mut owned_populations =
            admitted(AdmittedVec::with_capacity(populations.len(), workspace))?;
        for &population in populations {
            admitted(owned_populations.push(population))?;
        }
        Ok(Self {
            profile,
            documents,
            totals: owned_totals,
            populations: owned_populations,
        })
    }

    /// Prepare IDFs for explicitly named, distinct query terms in strictly
    /// ascending lexical order. Names are identity keys, already analyzed by
    /// the caller; this arithmetic API does not select an analyzer.
    ///
    /// # Errors
    /// Refuses every document frequency outside the corpus,
    /// even when no document will subsequently be scored.
    pub fn prepare_query(
        &self,
        frequencies: &[(&str, u64)],
    ) -> Result<PreparedQuery<'_, 'p>, TextError> {
        self.prepare_query_owned(frequencies, &WorkspaceCapability::default())
    }

    pub(crate) fn prepare_query_owned(
        &self,
        frequencies: &[(&str, u64)],
        workspace: &WorkspaceCapability,
    ) -> Result<PreparedQuery<'_, 'p>, TextError> {
        let mut terms = admitted(AdmittedVec::with_capacity(frequencies.len(), workspace))?;
        let native = workspace.is_bounded().then_some(workspace);
        let mut total = Scaled::ZERO;
        for &count in &self.totals {
            total = total.add(&Scaled::from_count(count), native)?;
        }
        let mut prior: Option<&str> = None;
        let mut frequency_sum = Scaled::ZERO;
        let mut maximum = Fixed::ZERO;
        let saturation_ceiling = K1.checked_add(Fixed::ONE)?;
        for (position, &(term, frequency)) in frequencies.iter().enumerate() {
            if term.is_empty() || prior.is_some_and(|prior| prior >= term) {
                return Err(query_error(
                    workspace,
                    NativeDiagnosticKind::Data,
                    DataRefusal::QueryTermOrder {
                        position,
                        term_bytes: term.len(),
                        prior_bytes: prior.map(str::len),
                    },
                )?);
            }
            prior = Some(term);
            frequency_sum =
                frequency_sum.add(&Scaled::from_count(u128::from(frequency)), native)?;
            if frequency_sum.greater_than(&total) {
                return Err(query_error(
                    workspace,
                    NativeDiagnosticKind::Data,
                    DataRefusal::QueryFrequencyTotal {
                        position,
                        frequency_sum: frequencies[..=position]
                            .iter()
                            .try_fold(0_u128, |sum, (_, frequency)| {
                                sum.checked_add(u128::from(*frequency))
                            }),
                        total: self
                            .totals
                            .iter()
                            .try_fold(0_u128, |sum, total| sum.checked_add(*total)),
                    },
                )?);
            }
            let idf = inverse_document_frequency(self.documents, frequency, native)?;
            maximum = maximum
                .checked_add_with(idf.checked_mul_with(saturation_ceiling, native)?, native)?;
            admitted(terms.push((QueryString::copy(term, workspace)?, frequency, idf)))?;
        }
        Ok(PreparedQuery {
            corpus: self,
            terms,
            workspace: workspace.clone(),
            bound: ScoreBound {
                maximum,
                profile: self.profile.fingerprint,
            },
        })
    }
}

/// Prepared, corpus-bound term statistics. IDFs are computed once per query
/// term and corpus, never accepted from a caller or recomputed per document.
#[derive(Debug)]
pub struct PreparedQuery<'c, 'p> {
    /// Corpus and profile that give the cached IDFs their meaning.
    corpus: &'c PreparedCorpus<'p>,
    /// `(term key, document_frequency, IDF)` in verified canonical term order.
    terms: AdmittedVec<(QueryString, u64, Fixed)>,
    workspace: WorkspaceCapability,
    bound: ScoreBound,
}

impl PreparedQuery<'_, '_> {
    /// Directed fixed-width envelope. Arithmetic overflow merely loosens the
    /// successful-score bound to the genuine saturation cap; semantic uncertainty
    /// requires visiting actual eligible records through the native scorer.
    pub(crate) fn range_bound(&self, ordinal: usize, fields: &[FieldEnvelope]) -> RangeBound {
        let (df, idf) = self
            .term_statistics(ordinal)
            .expect("prepared term ordinal");
        let cap = idf
            .checked_mul(K1.checked_add(Fixed::ONE).expect("constant saturation"))
            .expect("prepared term cap");
        let mut certified =
            self.corpus.documents != 0 && fields.len() == self.corpus.profile.fields.len();
        let mut pseudo = Some(0u128);
        for (at, ((input, field), &total)) in fields
            .iter()
            .zip(&self.corpus.profile.fields)
            .zip(self.corpus.totals.iter())
            .enumerate()
        {
            let population = self.corpus.populations.get(at).copied();
            let count = population.unwrap_or(self.corpus.documents);
            certified &= input.consistent
                && u128::from(input.maximum_length) <= total
                && (count != 0 || input.maximum_length == 0)
                && (df != 0 || input.maximum_frequency == 0);
            let remainder_fits = |length: u64, remaining: u64| {
                total
                    .checked_sub(u128::from(length))
                    .is_some_and(|rest| rest <= u128::from(remaining) * u128::from(u64::MAX))
            };
            if input.minimum_length == 0 {
                let remaining = if population.is_some_and(|n| n < self.corpus.documents) {
                    count
                } else {
                    count.saturating_sub(1)
                };
                certified &= remainder_fits(0, remaining);
            }
            if let Some(length) = input.minimum_positive_length {
                certified &= remainder_fits(length, count.saturating_sub(1));
            }
            if input.maximum_frequency == 0 {
                continue;
            }
            let normalization = input
                .minimum_active_length
                .filter(|length| *length != 0)
                .and_then(|length| {
                    if total == 0 {
                        return None;
                    }
                    let relative =
                        mul_div(u128::from(length) * u128::from(count), SCALE as u128, total)?;
                    let b = field.b.into_raw() as u128;
                    (SCALE as u128 - b).checked_add(mul_div(b, relative, SCALE as u128)?)
                })
                .filter(|value| *value != 0);
            certified &= normalization.is_some();
            let component = normalization.and_then(|norm| {
                let frequency = u128::from(input.maximum_frequency).checked_mul(SCALE as u128)?;
                let divided = mul_div(frequency, SCALE as u128, norm)?;
                mul_div(divided, field.weight.into_raw() as u128, SCALE as u128)
            });
            pseudo = pseudo.zip(component).and_then(|(a, b)| a.checked_add(b));
        }
        let upper = pseudo
            .and_then(|p| {
                let denominator = p.checked_add(K1.into_raw() as u128)?;
                let saturation = mul_div(p, (K1.into_raw() + SCALE) as u128, denominator)?;
                let raw = mul_div(idf.into_raw() as u128, saturation, SCALE as u128)?;
                Some(Fixed::from_raw(i128::try_from(raw).ok()?))
            })
            .unwrap_or(cap);
        RangeBound { upper, certified }
    }
    /// The actual prepared query's certified maximum and key width.
    pub const fn score_bound(&self) -> ScoreBound {
        self.bound
    }

    /// Validated document frequency and computed IDF for a query term.
    pub fn term_statistics(&self, ordinal: usize) -> Option<(u64, Fixed)> {
        self.terms
            .get(ordinal)
            .map(|(_, frequency, idf)| (*frequency, *idf))
    }

    /// One term's BM25F contribution after validating every field.
    ///
    /// # Errors
    /// Refuses a missing term, field count mismatch, impossible or out-of-bound
    /// document facts, undefined normalization, or an out-of-bound score.
    pub fn contribution(&self, ordinal: usize, fields: &[FieldInput]) -> Result<Fixed, TextError> {
        let workspace = self.workspace.is_bounded().then_some(&self.workspace);
        if self.corpus.documents == 0 {
            return Err(data_error(DataRefusal::EmptyCorpus, workspace));
        }
        let (df, idf) = self
            .term_statistics(ordinal)
            .ok_or_else(|| data_error(DataRefusal::QueryTermOrdinal { ordinal }, workspace))?;
        if fields.len() != self.corpus.profile.fields.len() {
            return Err(data_error(
                DataRefusal::DocumentFieldCount {
                    expected: self.corpus.profile.fields.len(),
                    actual: fields.len(),
                },
                workspace,
            ));
        }
        let mut pseudo = Scaled::ZERO;
        for (at, ((input, field), &total)) in fields
            .iter()
            .zip(&self.corpus.profile.fields)
            .zip(self.corpus.totals.iter())
            .enumerate()
        {
            let population = self.corpus.populations.get(at).copied();
            let documents = population.unwrap_or(self.corpus.documents);
            let remaining = if population.is_some_and(|count| count < self.corpus.documents)
                && input.length == 0
            {
                documents
            } else {
                documents.saturating_sub(1)
            };
            validate_field(*input, total, documents, remaining, df, workspace)?;
            if input.term_frequency == 0 {
                continue;
            }
            // Positive tf implies positive length and total. Form this ratio
            // from exact counts so an average below one raw unit stays usable.
            let count_product = u128::from(input.length) * u128::from(documents);
            let relative = Fixed::from_raw(
                i128::try_from(
                    mul_div(count_product, SCALE as u128, total)
                        .expect("length <= total bounds the ratio by a u64 population at scale"),
                )
                .expect("a u64 population at scale fits i128"),
            );
            let normalization = Fixed::ONE
                .checked_sub_with(field.b, workspace)?
                .checked_add_with(field.b.checked_mul_with(relative, workspace)?, workspace)?;
            if normalization <= Fixed::ZERO {
                return Err(arithmetic_error(
                    crate::arithmetic::ArithmeticRefusal::FieldNormalization {
                        b: field.b.into_raw(),
                        relative: relative.into_raw(),
                        normalized: normalization.into_raw(),
                    },
                    workspace,
                ));
            }
            let frequency = Scaled::from_fixed(from_count(input.term_frequency, workspace)?);
            pseudo = pseudo.add(
                &frequency
                    .div(&Scaled::from_fixed(normalization), workspace)?
                    .mul(&Scaled::from_fixed(field.weight), workspace)?,
                workspace,
            )?;
        }
        let saturation = pseudo
            .mul(
                &Scaled::from_fixed(K1.checked_add_with(Fixed::ONE, workspace)?),
                workspace,
            )?
            .div(&pseudo.add(&Scaled::from_fixed(K1), workspace)?, workspace)?
            .into_fixed(workspace)?;
        self.bound
            .validate_with(idf.checked_mul_with(saturation, workspace)?, workspace)
    }

    /// Score one document against all prepared terms, in their canonical order.
    /// An empty query is zero in a nonempty corpus. An empty corpus contains
    /// no document to score.
    ///
    /// # Errors
    /// Refuses a term count mismatch, invalid field input, or a score outside
    /// the exact profile bound.
    pub fn score(&self, terms: &[Vec<FieldInput>]) -> Result<BoundedScore, TextError> {
        if self.corpus.documents == 0 {
            return Err(DataRefusal::EmptyCorpus.into_error());
        }
        if terms.len() != self.terms.len() {
            return Err(DataRefusal::QueryTermCount {
                expected: self.terms.len(),
                actual: terms.len(),
            }
            .into_error());
        }
        let mut score = Fixed::ZERO;
        let mut frequencies =
            FieldBuffer::<u64>::new(self.corpus.profile.fields.len(), &self.workspace)?;
        for (ordinal, fields) in terms.iter().enumerate() {
            if fields
                .iter()
                .map(|field| field.length)
                .ne(terms[0].iter().map(|field| field.length))
            {
                return Err(DataRefusal::FieldLengthsDisagree {
                    ordinal,
                    first: terms[0].iter().map(|field| field.length).collect(),
                    found: fields.iter().map(|field| field.length).collect(),
                }
                .into_error());
            }
            let contribution = self.contribution(ordinal, fields)?;
            for (sum, field) in frequencies.iter_mut().zip(fields) {
                let running = *sum;
                let exceeds = || {
                    DataRefusal::TermFrequencyExceedsLength {
                        ordinal,
                        running,
                        term_frequency: field.term_frequency,
                        length: field.length,
                    }
                    .into_error()
                };
                *sum = sum.checked_add(field.term_frequency).ok_or_else(exceeds)?;
                if *sum > field.length {
                    return Err(exceeds());
                }
            }
            score = score.checked_add(contribution)?;
        }
        Ok(BoundedScore {
            value: self.bound.validate(score)?,
            bound: self.bound,
        })
    }
}

/// Validate raw facts before considering zero contribution shortcuts.
fn validate_field(
    input: FieldInput,
    total: u128,
    documents: u64,
    remaining: u64,
    df: u64,
    workspace: Option<&WorkspaceCapability>,
) -> Result<(), TextError> {
    if input.term_frequency > input.length || u128::from(input.length) > total {
        return Err(data_error(
            DataRefusal::FieldInputInconsistent {
                term_frequency: input.term_frequency,
                length: input.length,
                total,
            },
            workspace,
        ));
    }
    if total - u128::from(input.length) > u128::from(remaining) * u128::from(u64::MAX) {
        return Err(data_error(
            DataRefusal::RemainingCorpusTotal {
                total,
                length: input.length,
                remaining,
            },
            workspace,
        ));
    }
    if (documents == 0 && input.length != 0) || (df == 0 && input.term_frequency != 0) {
        return Err(data_error(
            DataRefusal::EmptyCorpusMember {
                documents,
                document_frequency: df,
                term_frequency: input.term_frequency,
                length: input.length,
            },
            workspace,
        ));
    }
    Ok(())
}

/// Shifted IDF, checked before any zero-contribution shortcuts.
/// At large corpus sizes a positive real value may round to exact zero.
fn inverse_document_frequency(
    documents: u64,
    frequency: u64,
    workspace: Option<&WorkspaceCapability>,
) -> Result<Fixed, TextError> {
    if frequency > documents {
        return Err(data_error(
            DataRefusal::DocumentFrequency {
                frequency,
                documents,
            },
            workspace,
        ));
    }
    let half = Fixed::from_raw(500_000_000_000);
    let numerator =
        from_count(documents - frequency, workspace)?.checked_add_with(half, workspace)?;
    let denominator = from_count(frequency, workspace)?.checked_add_with(half, workspace)?;
    Fixed::ONE
        .checked_add_with(
            numerator.checked_div_with(denominator, workspace)?,
            workspace,
        )?
        .ln_with(workspace)
}

/// A bounded corpus count, exactly at the public scale.
fn from_count(value: u64, _workspace: Option<&WorkspaceCapability>) -> Result<Fixed, TextError> {
    Ok(Fixed::from_raw(i128::from(value) * SCALE))
}

/// Require an absolute, lexically valid RDF predicate IRI.
fn validate_predicate(predicate: &TermValue) -> Result<(), TextError> {
    let TermValue::Iri(iri) = predicate else {
        return Err(
            crate::configuration::ConfigurationRefusal::RankingPredicate {
                predicate: predicate.clone(),
            }
            .into_error(),
        );
    };
    let parsed = purrdf_core::parse_iri(iri).map_err(|error| {
        crate::configuration::ConfigurationRefusal::RankingIri {
            iri: iri.clone(),
            cause: error,
        }
        .into_error()
    })?;
    if !parsed.has_scheme() {
        return Err(
            crate::configuration::ConfigurationRefusal::RelativeRankingIri { iri: iri.clone() }
                .into_error(),
        );
    }
    Ok(())
}
