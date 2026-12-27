// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! XSD value spaces, walked once into the internal relations OWL 2 RL Table 8 reads.
//!
//! # The problem Table 8 poses
//!
//! Four of the five `dt-*` rules are written with NO triple premise. `dt-type2` ranges
//! over "each literal `lt` and each datatype `dt` supported in OWL 2 RL such that the data
//! value of `lt` is in the value space of `dt`"; `dt-eq` and `dt-diff` range over "all
//! literals" with the same or different data values; `dt-not-type` over each literal whose
//! datatype does not accept it. None of those is a join over triples — it is arithmetic
//! over XSD values — and none of them is finite as written, because "all literals" is an
//! infinite set.
//!
//! This module answers both problems at once. It ranges over the literals the DATASET
//! HOLDS, decides value-space membership with `purrdf-xsd`, and materializes the answer as
//! four internal relations the clauses in [`crate::calculus::dt`] join against:
//!
//! ```text
//! DT_VALUE(literal, datatype)      the literal's value lies in that datatype's value space
//! DT_EQUAL(lt1, lt2)               two literals denote ONE data value (REFLEXIVE, both ways)
//! DT_DIFFERENT(lt1, lt2)           two EQUATED literals denote DIFFERENT values (one orientation)
//! DT_ILL_TYPED(literal, datatype)  the literal's OWN datatype does not accept its lexical
//! ```
//!
//! # `DT_DIFFERENT` is materialized ON DEMAND, and that is exact
//!
//! An inequality over `n` values is `n²` pairs, so writing the relation out in full costs
//! quadratic time and memory in the literals of the dataset. Exactly one clause reads it,
//! `dt-diff`, and that clause also requires `T(?lt1, owl:sameAs, ?lt2)`. A pair the closure
//! never equates is therefore a row nothing can match.
//!
//! So the seed carries no `DT_DIFFERENT` row. Once a fixpoint is reached, the literals it
//! equated are looked up here ([`LiteralIndex::difference`]). If two of them denote
//! different values, their row joins the seed and the evaluation runs again, until a
//! fixpoint equates no further pair. That last fixpoint is the one the full relation gives:
//! every row it lacks has no partner in `owl:sameAs`. A consistent dataset equates only
//! literals with one value, so it is evaluated once and holds no row of this relation.
//!
//! Restricting to the literals the dataset holds is the
//! [`Construct::DatatypeValueSpace`](crate::Construct::DatatypeValueSpace) boundary, which
//! every lane that fires these rules reports for every input. It is not a shortcut: a
//! forward chase cannot materialize an infinite premise, and a closure that claimed to have
//! is the failure a [`ReasoningReport`](crate::ReasoningReport) exists to prevent.
//!
//! # Membership is decided by the LEXICAL form, and that is a stated incompleteness
//!
//! `purrdf-xsd` maps a lexical form to a value; it does not expose "is this value in that
//! datatype's value space" as a predicate. So membership is decided as: the literal's
//! lexical form parses under the candidate datatype AND denotes the same value it denotes
//! under its own. That is exact whenever the two datatypes share a lexical space —
//! `"1"^^xsd:integer` is correctly found in `xsd:decimal`, `xsd:long`, `xsd:byte` and every
//! other integer facet whose range admits it — and it is INCOMPLETE where a value is in a
//! datatype's value space but its lexical form is not in that datatype's lexical space:
//! `"1.0"^^xsd:decimal` denotes an integer value and is not found in `xsd:integer`, because
//! `1.0` is not an `xsd:integer` lexical. The same boundary names it.
//!
//! # A datatype `purrdf-xsd` does not model is not JUDGED
//!
//! Three of the thirty-two datatypes OWL 2 RL supports — `rdf:PlainLiteral`,
//! `rdf:XMLLiteral` and `rdfs:Literal` — have no XSD value space and `purrdf-xsd` models
//! none of them. A literal carrying one is neither typed by `dt-type2` nor condemned by
//! `dt-not-type`: an unrecognized datatype is an absence of judgement, not a verdict, which
//! is the same treatment RDF 1.2 Semantics gives a datatype outside the recognized set.
//! The same holds for a language-tagged literal, whose datatype is `rdf:langString` or
//! `rdf:dirLangString` by C0.1 and whose value space is pairs, not XSD values.
//!
//! # Determinism
//!
//! The literals are gathered into a `BTreeMap` keyed by their store surface and walked in
//! that order, and the datatypes are walked in
//! [`SUPPORTED_DATATYPES`](crate::calculus::dt::SUPPORTED_DATATYPES) order, so the emitted
//! facts are a pure function of the dataset.

use std::collections::BTreeMap;

use purrdf_xsd::{XsdValue, data_value_cmp, numeric_total_cmp, parse_by_iri, value_eq};

use crate::calculus::dt::SUPPORTED_DATATYPES;
use crate::lists::{
    DT_DIFFERENT_RELATION, DT_EQUAL_RELATION, DT_ILL_TYPED_RELATION, DT_VALUE_RELATION,
    INTERNAL_GRAPH, InternalFact,
};

/// The literals one dataset's default graph holds, by store surface.
///
/// Built during the pass that seeds the fact store, so deciding Table 8 costs no second
/// traversal of the dataset. It outlives the seeding, because `DT_DIFFERENT` is decided
/// for the literals a fixpoint equates.
#[derive(Debug, Default)]
pub(crate) struct LiteralIndex {
    /// Store surface → `(lexical form, datatype IRI)`, in surface order.
    literals: BTreeMap<String, (String, String)>,
}

impl LiteralIndex {
    /// Record one literal by the surface the store holds it under.
    ///
    /// A language-tagged literal is deliberately NOT recorded: its datatype is
    /// `rdf:langString` or `rdf:dirLangString`, whose value space is not an XSD one, so
    /// there is nothing here to decide about it. See the [module docs](self).
    pub(crate) fn observe(&mut self, surface: &str, lexical: &str, datatype: &str, tagged: bool) {
        if tagged {
            return;
        }
        self.literals
            .entry(surface.to_owned())
            .or_insert_with(|| (lexical.to_owned(), datatype.to_owned()));
    }

    /// Every datatype IRI the recorded literals carry, so [`crate::engine`] can record the
    /// value each one reads back as before evaluation starts.
    ///
    /// A datatype the pre-pass names in `DT_VALUE` or `DT_ILL_TYPED` is a TERM of the fact
    /// store, and the store's surface dictionary must be total over the terms it holds —
    /// including the datatype of an ill-typed literal, which need not be one of the
    /// thirty-two [`SUPPORTED_DATATYPES`] the program's own constants cover.
    pub(crate) fn datatypes(&self) -> impl Iterator<Item = &str> {
        self.literals
            .values()
            .map(|(_, datatype)| datatype.as_str())
    }

    /// Decide Table 8 over the recorded literals, as internal facts. `DT_DIFFERENT` is not
    /// among them; see [`Self::difference`].
    ///
    /// Never fails: a lexical form `purrdf-xsd` refuses is a `DT_ILL_TYPED` row, which is
    /// `dt-not-type`'s premise, rather than an error raised here. The rule decides what an
    /// ill-typed literal MEANS; this pass only decides that it is one.
    pub(crate) fn materialize(&self) -> Vec<InternalFact> {
        let mut facts = Vec::new();
        // The value each literal denotes under its OWN datatype, or `None` when that
        // datatype is one `purrdf-xsd` does not model — an absence of judgement.
        let mut values: BTreeMap<&str, XsdValue> = BTreeMap::new();
        for (surface, (lexical, datatype)) in &self.literals {
            match parse_by_iri(lexical, datatype) {
                Ok(Some(value)) => {
                    let _ = values.insert(surface.as_str(), value);
                }
                // Recognized datatype, refused lexical: the literal is ILL TYPED.
                Err(_) => facts.push(InternalFact {
                    subject: surface.clone(),
                    predicate: DT_ILL_TYPED_RELATION,
                    object: iri_surface(datatype),
                    graph: INTERNAL_GRAPH.to_owned(),
                }),
                // Unrecognized datatype: no judgement either way.
                Ok(None) => {}
            }
        }

        // `dt-type2` — one row per (literal, supported datatype) whose value space holds
        // the literal's value.
        for (surface, value) in &values {
            let (lexical, _) = &self.literals[*surface];
            for candidate in SUPPORTED_DATATYPES {
                if in_value_space(lexical, candidate, value) {
                    facts.push(InternalFact {
                        subject: (*surface).to_owned(),
                        predicate: DT_VALUE_RELATION,
                        object: iri_surface(candidate),
                        graph: INTERNAL_GRAPH.to_owned(),
                    });
                }
            }
        }

        // `dt-eq` — the literals of each data value, in BOTH orientations and with the
        // reflexive pairs, because `dt-eq` concludes `owl:sameAs` and the reflexive row is
        // what makes that rule agree with `eq-ref` about a literal and itself.
        //
        // Sorting by value puts one value's literals next to each other, and the stable
        // sort keeps their surface order. Values of two different spaces never tie.
        let mut by_value: Vec<(&str, &XsdValue)> = values
            .iter()
            .map(|(surface, value)| (*surface, value))
            .collect();
        by_value.sort_by(|(_, left), (_, right)| data_value_cmp(left, right));
        for one_value in
            by_value.chunk_by(|(_, left), (_, right)| data_value_cmp(left, right).is_eq())
        {
            // `NaN` is not equal to itself, so its literals get no row at all.
            if !same_data_value(one_value[0].1, one_value[0].1) {
                continue;
            }
            for (left, _) in one_value {
                for (right, _) in one_value {
                    facts.push(InternalFact {
                        subject: (*left).to_owned(),
                        predicate: DT_EQUAL_RELATION,
                        object: (*right).to_owned(),
                        graph: INTERNAL_GRAPH.to_owned(),
                    });
                }
            }
        }
        facts
    }

    /// The `DT_DIFFERENT` row of two terms the closure equated, if both are literals that
    /// denote different data values. See the [module docs](self).
    ///
    /// The row has ONE orientation, `left < right` in surface order, whichever way round
    /// the terms are given. `eq-sym` closes `owl:sameAs` under symmetry, so `dt-diff` finds
    /// the pair through that orientation however the equality was derived.
    ///
    /// INCOMPARABLE values count as different, because "different data value" is what
    /// `dt-diff` says and two values in different spaces are certainly not the same one. A
    /// literal without a value is not judged: an ill-typed one is `dt-not-type`'s, and an
    /// unmodelled datatype has none to compare.
    pub(crate) fn difference(&self, one: &str, other: &str) -> Option<InternalFact> {
        if one == other || same_data_value(&self.value(one)?, &self.value(other)?) {
            return None;
        }
        Some(InternalFact {
            subject: one.min(other).to_owned(),
            predicate: DT_DIFFERENT_RELATION,
            object: one.max(other).to_owned(),
            graph: INTERNAL_GRAPH.to_owned(),
        })
    }

    /// Whether no two of the recorded literals could need a `DT_DIFFERENT` row.
    pub(crate) fn has_no_pair(&self) -> bool {
        self.literals.len() < 2
    }

    /// The value of a recorded literal under its own datatype.
    fn value(&self, surface: &str) -> Option<XsdValue> {
        let (lexical, datatype) = self.literals.get(surface)?;
        parse_by_iri(lexical, datatype).ok()?
    }

    /// Every `DT_DIFFERENT` row over the recorded literals: the full relation the rows on
    /// demand stand in for.
    #[cfg(test)]
    pub(crate) fn every_difference(&self) -> Vec<InternalFact> {
        let surfaces: Vec<&String> = self.literals.keys().collect();
        let mut rows = Vec::new();
        for (index, left) in surfaces.iter().enumerate() {
            for right in &surfaces[index + 1..] {
                rows.extend(self.difference(left, right));
            }
        }
        rows
    }
}

/// The store surface of a constant IRI: `<iri>`.
///
/// A datatype names a TERM in `DT_VALUE` and `DT_ILL_TYPED`, and `dt-type2` writes that
/// term into the OBJECT of an `rdf:type` triple, so it has to be the same bytes
/// `crate::engine::surface_of` would render for the same IRI. Bracketing here rather than
/// carrying the bare IRI is what makes a pre-pass row and a clause constant the same term.
fn iri_surface(iri: &str) -> String {
    format!("<{iri}>")
}

/// Whether two literal values are one data value: [`value_eq`], except that an
/// `xsd:integer`/`xsd:decimal` value meets an `xsd:float`/`xsd:double` one EXACTLY
/// ([`numeric_total_cmp`]) rather than by rounding the exact one to binary.
///
/// SPARQL's numeric promotion would make `10^41` and `10^41 + 1` both equal to the
/// double nearest them while different from each other, and `dt-eq` would then close
/// two different integers into one through `owl:sameAs` — a spurious contradiction
/// with `dt-diff`. Exact comparison keeps equality transitive across the numeric
/// tower: `"1"^^xsd:integer` is still the double `1.0E0`, because their values are one
/// number, and no two different exact values can share a binary neighbour.
fn same_data_value(a: &XsdValue, b: &XsdValue) -> bool {
    if a.is_numeric() && b.is_numeric() && a.is_exact_numeric() != b.is_exact_numeric() {
        return numeric_total_cmp(a, b) == Some(std::cmp::Ordering::Equal);
    }
    value_eq(a, b)
}

/// Whether `value` — the value `lexical` denotes under its own datatype — also lies in
/// `candidate`'s value space, decided through `candidate`'s LEXICAL space.
///
/// See the [module docs](self) for why that is exact for the integer tower and incomplete
/// across lexical spaces, and why it is a boundary rather than a defect.
fn in_value_space(lexical: &str, candidate: &str, value: &XsdValue) -> bool {
    matches!(parse_by_iri(lexical, candidate), Ok(Some(other)) if same_data_value(value, &other))
}

#[cfg(test)]
mod tests {
    use super::LiteralIndex;
    use crate::lists::{DT_EQUAL_RELATION, DT_ILL_TYPED_RELATION, DT_VALUE_RELATION};

    /// `xsd:byte`.
    use purrdf_xsd::datatype::XSD_BYTE;
    /// `xsd:decimal`.
    use purrdf_xsd::datatype::XSD_DECIMAL;
    /// `xsd:double`.
    use purrdf_xsd::datatype::XSD_DOUBLE;
    /// `xsd:integer`.
    use purrdf_xsd::datatype::XSD_INTEGER;
    /// `xsd:string`.
    use purrdf_xsd::datatype::XSD_STRING;

    /// An index over one typed literal, under the surface the store would hold it by.
    fn index_of(pairs: &[(&str, &str, &str)]) -> LiteralIndex {
        let mut index = LiteralIndex::default();
        for &(surface, lexical, datatype) in pairs {
            index.observe(surface, lexical, datatype, false);
        }
        index
    }

    /// The rows of one relation, as `(subject, object)` pairs, with `DT_DIFFERENT` in full.
    fn rows(index: &LiteralIndex, relation: &str) -> Vec<(String, String)> {
        index
            .materialize()
            .into_iter()
            .chain(index.every_difference())
            .filter(|fact| fact.predicate == relation)
            .map(|fact| (fact.subject, fact.object))
            .collect()
    }

    #[test]
    fn any_uri_typing_and_equality_use_the_native_primitive() {
        use purrdf_xsd::datatype::XSD_ANY_URI;
        let index = index_of(&[
            ("a", " \ta b\r ", XSD_ANY_URI),
            ("b", "a b", XSD_ANY_URI),
            ("c", "a b", XSD_STRING),
            ("d", "a%20b", XSD_ANY_URI),
            ("e", "invalid\0", XSD_ANY_URI),
        ]);
        let equal = rows(&index, DT_EQUAL_RELATION);
        assert!(equal.contains(&("a".to_owned(), "b".to_owned())));
        assert!(!equal.contains(&("a".to_owned(), "c".to_owned())));
        assert!(!equal.contains(&("a".to_owned(), "d".to_owned())));
        assert_eq!(
            rows(&index, DT_ILL_TYPED_RELATION),
            vec![("e".to_owned(), super::iri_surface(XSD_ANY_URI))]
        );
        let typed = rows(&index, DT_VALUE_RELATION);
        assert!(typed.contains(&("a".to_owned(), super::iri_surface(XSD_ANY_URI))));
        assert!(!typed.contains(&("a".to_owned(), super::iri_surface(XSD_STRING))));
        assert!(!typed.contains(&("c".to_owned(), super::iri_surface(XSD_ANY_URI))));
    }

    /// Two integers past the double's precision are each DIFFERENT from the double
    /// nearest them, and from each other: equality across the numeric tower is exact,
    /// so `dt-eq` can never close two different integers into one value through a
    /// shared binary neighbour. Literals past `i128` are well typed and valued exactly.
    #[test]
    fn equality_with_a_double_is_exact_at_any_size() {
        let big = "100000000000000000000000000000000000000000";
        let next = "100000000000000000000000000000000000000001";
        let index = index_of(&[
            ("a", big, XSD_INTEGER),
            ("b", next, XSD_INTEGER),
            ("c", "1.0E41", XSD_DOUBLE),
            ("d", &format!("{big}.000"), XSD_DECIMAL),
            ("e", "0.10000000000000000001", XSD_DECIMAL),
            ("f", "0.1", XSD_DECIMAL),
        ]);
        assert_eq!(rows(&index, DT_ILL_TYPED_RELATION), Vec::new());
        let equal = rows(&index, DT_EQUAL_RELATION);
        for pair in [("a", "c"), ("b", "c"), ("c", "a"), ("a", "b")] {
            assert!(
                !equal.contains(&(pair.0.to_owned(), pair.1.to_owned())),
                "{pair:?} in {equal:?}"
            );
        }
        for pair in [("a", "d"), ("d", "a"), ("c", "c"), ("e", "e")] {
            assert!(
                equal.contains(&(pair.0.to_owned(), pair.1.to_owned())),
                "{pair:?} missing from {equal:?}"
            );
        }
        let different = rows(&index, super::DT_DIFFERENT_RELATION);
        for pair in [("a", "b"), ("a", "c"), ("b", "c"), ("e", "f")] {
            assert!(
                different.contains(&(pair.0.to_owned(), pair.1.to_owned())),
                "{pair:?} missing from {different:?}"
            );
        }
        // Neighbour: an exact value that IS a double's value equals it, both ways.
        let index = index_of(&[
            ("i", "1", XSD_INTEGER),
            ("j", "1.0E0", XSD_DOUBLE),
            ("k", "0.5", XSD_DECIMAL),
            ("l", "5.0E-1", XSD_DOUBLE),
        ]);
        let equal = rows(&index, DT_EQUAL_RELATION);
        for pair in [("i", "j"), ("j", "i"), ("k", "l"), ("l", "k")] {
            assert!(
                equal.contains(&(pair.0.to_owned(), pair.1.to_owned())),
                "{pair:?} missing from {equal:?}"
            );
        }
        // `dt-type2`: the value past i128 is in the unbounded integer types only.
        let found: Vec<String> = rows(&index_of(&[("a", big, XSD_INTEGER)]), DT_VALUE_RELATION)
            .into_iter()
            .map(|(_, datatype)| datatype)
            .collect();
        assert!(found.contains(&format!("<{XSD_INTEGER}>")), "{found:?}");
        assert!(
            found.iter().any(|d| d.ends_with("#positiveInteger>")),
            "{found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|d| d.ends_with("#long>") || d == &format!("<{XSD_BYTE}>"))
        );
    }

    /// `dt-type2` finds a value in EVERY supported datatype whose lexical space accepts
    /// it, which for `"1"^^xsd:integer` is the whole integer tower plus `xsd:decimal`.
    #[test]
    fn an_integer_is_found_in_the_integer_tower() {
        let index = index_of(&[("\"1\"^^<{XSD_INTEGER}>", "1", XSD_INTEGER)]);
        let found: Vec<String> = rows(&index, DT_VALUE_RELATION)
            .into_iter()
            .map(|(_, datatype)| datatype)
            .collect();
        for expected in [XSD_INTEGER, XSD_DECIMAL, XSD_BYTE] {
            let bracketed = format!("<{expected}>");
            assert!(found.contains(&bracketed), "{expected}: {found:?}");
        }
        assert!(
            !found.contains(&format!("<{XSD_STRING}>")),
            "an integer is not a string: {found:?}"
        );
        // `xsd:negativeInteger` does not admit 1, so the range facets really are checked
        // rather than the tower being accepted wholesale.
        assert!(
            !found.iter().any(|d| d.ends_with("#negativeInteger")),
            "{found:?}"
        );
    }

    /// `dt-eq` relates two lexically different literals with ONE value, and is reflexive.
    #[test]
    fn two_spellings_of_one_value_are_equal() {
        let index = index_of(&[("a", "1", XSD_INTEGER), ("b", "01", XSD_INTEGER)]);
        let equal = rows(&index, DT_EQUAL_RELATION);
        for pair in [("a", "a"), ("a", "b"), ("b", "a"), ("b", "b")] {
            assert!(
                equal.contains(&(pair.0.to_owned(), pair.1.to_owned())),
                "{pair:?} missing from {equal:?}"
            );
        }
        // Two DIFFERENT values land in the other relation, and only there.
        let index = index_of(&[("a", "1", XSD_INTEGER), ("b", "2", XSD_INTEGER)]);
        let equal = rows(&index, DT_EQUAL_RELATION);
        let different = rows(&index, super::DT_DIFFERENT_RELATION);
        assert!(
            !equal.contains(&("a".to_owned(), "b".to_owned())),
            "{equal:?}"
        );
        assert!(
            equal.contains(&("a".to_owned(), "a".to_owned())),
            "{equal:?}"
        );
        assert!(
            different.contains(&("a".to_owned(), "b".to_owned())),
            "{different:?}"
        );
        assert!(
            !different.contains(&("a".to_owned(), "a".to_owned())),
            "a literal is never different from itself: {different:?}"
        );
        assert!(
            !different.contains(&("b".to_owned(), "a".to_owned())),
            "DT_DIFFERENT carries ONE orientation; `eq-sym` supplies the other: \
             {different:?}"
        );
    }

    /// Grouping by value yields the rows a comparison of every pair yields, and
    /// `DT_DIFFERENT` is the rest of the pairs.
    #[test]
    fn grouping_agrees_with_comparing_every_pair() {
        use purrdf_xsd::datatype::{
            XSD_ANY_URI, XSD_BASE64_BINARY, XSD_BOOLEAN, XSD_DATE, XSD_DATE_TIME, XSD_DURATION,
            XSD_FLOAT, XSD_G_YEAR, XSD_HEX_BINARY,
        };
        let literals = [
            ("1", XSD_INTEGER),
            ("01", XSD_INTEGER),
            ("1.0", XSD_DECIMAL),
            ("1.0E0", XSD_DOUBLE),
            ("1", XSD_FLOAT),
            ("1", XSD_BYTE),
            ("1", XSD_STRING),
            ("1", XSD_ANY_URI),
            ("1", XSD_BOOLEAN),
            ("true", XSD_BOOLEAN),
            ("0", XSD_INTEGER),
            ("-0.0", XSD_DOUBLE),
            ("NaN", XSD_DOUBLE),
            ("NaN", XSD_FLOAT),
            ("INF", XSD_DOUBLE),
            ("INF", XSD_FLOAT),
            ("cat", XSD_INTEGER),
            ("00", XSD_HEX_BINARY),
            ("AA==", XSD_BASE64_BINARY),
            ("2000-01-01T12:00:00Z", XSD_DATE_TIME),
            ("2000-01-01T13:00:00+01:00", XSD_DATE_TIME),
            ("2000-01-01T12:00:00", XSD_DATE_TIME),
            ("2000-01-01T12:00:00.0", XSD_DATE_TIME),
            ("2000-01-01", XSD_DATE),
            ("2000", XSD_G_YEAR),
            ("P1M", XSD_DURATION),
            ("P30D", XSD_DURATION),
            ("PT720H", XSD_DURATION),
        ];
        let surfaces: Vec<String> = literals
            .iter()
            .map(|(lexical, datatype)| format!("\"{lexical}\"^^<{datatype}>"))
            .collect();
        let mut index = LiteralIndex::default();
        for (surface, (lexical, datatype)) in surfaces.iter().zip(literals) {
            index.observe(surface, lexical, datatype, false);
        }
        let mut equal = Vec::new();
        let mut different = Vec::new();
        for left in &surfaces {
            for right in &surfaces {
                let (Some(one), Some(other)) = (index.value(left), index.value(right)) else {
                    continue;
                };
                if super::same_data_value(&one, &other) {
                    equal.push((left.clone(), right.clone()));
                } else if left < right {
                    different.push((left.clone(), right.clone()));
                }
            }
        }
        let sorted = |mut pairs: Vec<(String, String)>| {
            pairs.sort();
            pairs
        };
        assert_eq!(sorted(rows(&index, DT_EQUAL_RELATION)), sorted(equal));
        assert_eq!(
            sorted(rows(&index, super::DT_DIFFERENT_RELATION)),
            sorted(different)
        );
        // The seed itself holds none of the differences.
        assert!(
            index
                .materialize()
                .iter()
                .all(|fact| fact.predicate != super::DT_DIFFERENT_RELATION)
        );
    }

    /// A lexical form its own datatype refuses is ILL TYPED — `dt-not-type`'s premise —
    /// and is judged by nothing else.
    #[test]
    fn an_ill_typed_literal_is_named_and_not_valued() {
        let index = index_of(&[("bad", "cat", XSD_INTEGER)]);
        assert_eq!(
            rows(&index, DT_ILL_TYPED_RELATION),
            vec![("bad".to_owned(), format!("<{XSD_INTEGER}>"))]
        );
        assert_eq!(rows(&index, DT_VALUE_RELATION), [] as [_; 0]);
        assert_eq!(rows(&index, DT_EQUAL_RELATION), [] as [_; 0]);
        assert_eq!(rows(&index, super::DT_DIFFERENT_RELATION), [] as [_; 0]);
    }

    /// A datatype `purrdf-xsd` does not model is not JUDGED: no typing, no clash.
    #[test]
    fn an_unmodelled_datatype_is_not_judged() {
        let index = index_of(&[(
            "x",
            "<p/>",
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral",
        )]);
        assert_eq!(index.materialize(), [] as [_; 0]);
        // …and neither is a language-tagged literal, which is not recorded at all.
        let mut tagged = LiteralIndex::default();
        tagged.observe(
            "\"cat\"@en",
            "cat",
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString",
            true,
        );
        assert_eq!(tagged.materialize(), [] as [_; 0]);
    }
}
