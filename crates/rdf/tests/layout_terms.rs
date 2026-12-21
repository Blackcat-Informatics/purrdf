// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RDF terms of fixed state layout fields: the admitted domain round-trips
//! as canonical terms, a noncanonical lexical form is kept by value or
//! declined under exact term fidelity, and terms outside the layout's domain
//! are refused before any byte changes. The written image is published as a
//! hex golden under `tests/golden/`.

#[path = "support/typed_literal.rs"]
mod typed_literal;

use typed_literal::literal;

use purrdf_testkit::text::hex_dump;

use purrdf_core::TermValue;
use purrdf_model::layout::{
    DictionarySpec, EntrySpec, FieldSpec, InstanceId, KindSpec, Layout, LayoutSpec, PhysicalSpec,
    PlacementSpec, SchemaSpec, SharedLayout, StateImage, TableSpec,
};
use purrdf_rdf::resource::{
    Cardinality, Field, LayoutBinding, LayoutTermError, Mapping, TermFidelity, ValueError,
    ValueKind,
};
use purrdf_xsd::XsdDatatype;

const EX: &str = "http://example.org/";

fn place(field: u32, bit_offset: u64) -> PlacementSpec {
    PlacementSpec {
        field,
        bit_offset,
        stride_bits: 0,
        big_endian: false,
    }
}

fn layout() -> SharedLayout {
    let spec = LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "temperature".to_owned(),
                    KindSpec::Signed { bits: 16 },
                    Some(4),
                ),
                FieldSpec::new(
                    2,
                    "exposure".to_owned(),
                    KindSpec::Unsigned { bits: 16 },
                    Some(4),
                ),
                FieldSpec::new(
                    3,
                    "temperature-present".to_owned(),
                    KindSpec::Presence { of: 1 },
                    Some(4),
                ),
                FieldSpec::new(
                    4,
                    "level".to_owned(),
                    KindSpec::Enum {
                        bits: 2,
                        dictionary: 1,
                    },
                    None,
                ),
                FieldSpec::new(
                    5,
                    "label".to_owned(),
                    KindSpec::Reference { bits: 2, table: 1 },
                    None,
                ),
                FieldSpec::new(
                    6,
                    "load".to_owned(),
                    KindSpec::Scaled {
                        bits: 12,
                        signed: true,
                        exponent: -1,
                        unit: "http://example.org/unit/percent".to_owned(),
                    },
                    None,
                ),
                FieldSpec::new(7, "flag".to_owned(), KindSpec::Boolean, None),
                FieldSpec::new(8, "tag".to_owned(), KindSpec::Bytes { length: 2 }, None),
                FieldSpec::new(9, "total".to_owned(), KindSpec::Unsigned { bits: 64 }, None),
                FieldSpec::new(10, "count".to_owned(), KindSpec::Signed { bits: 32 }, None),
            ],
            records: vec![],
            dictionaries: vec![DictionarySpec {
                id: 1,
                name: "level".to_owned(),
                entries: ["low", "high"]
                    .iter()
                    .zip(0..)
                    .map(|(name, code)| EntrySpec {
                        code,
                        name: format!("{EX}level/{name}"),
                    })
                    .collect(),
            }],
            tables: vec![TableSpec {
                id: 1,
                name: "labels".to_owned(),
                values: vec![b"alpha".to_vec(), b"beta".to_vec()],
            }],
        },
        physical: PhysicalSpec {
            size: 40,
            placements: vec![
                PlacementSpec {
                    field: 1,
                    bit_offset: 0,
                    stride_bits: 32,
                    big_endian: false,
                },
                PlacementSpec {
                    field: 2,
                    bit_offset: 16,
                    stride_bits: 32,
                    big_endian: false,
                },
                place(3, 128),
                place(4, 132),
                place(5, 134),
                place(6, 136),
                place(7, 148),
                place(8, 152),
                place(9, 168),
                place(10, 232),
            ],
            reserved: vec![],
        },
    };
    Layout::compile_shared(spec).expect("the declaration compiles")
}

const FIELDS: &[Field<'static>] = &[
    Field::literal::<i64>(
        "temperature",
        "http://example.org/temperature",
        Cardinality::Optional,
        XsdDatatype::Short,
    ),
    Field::literal::<u64>(
        "exposure",
        "http://example.org/exposure",
        Cardinality::Scalar,
        XsdDatatype::UnsignedShort,
    ),
    Field {
        name: "level",
        predicate: "http://example.org/level",
        cardinality: Cardinality::Scalar,
        value: ValueKind::Reference {
            class: "http://example.org/Level",
        },
    },
    Field::literal::<String>(
        "label",
        "http://example.org/label",
        Cardinality::Scalar,
        XsdDatatype::String,
    ),
    Field::literal::<String>(
        "load",
        "http://example.org/load",
        Cardinality::Scalar,
        XsdDatatype::Decimal,
    ),
    Field::literal::<bool>(
        "flag",
        "http://example.org/flag",
        Cardinality::Scalar,
        XsdDatatype::Boolean,
    ),
    Field::literal::<purrdf_model::Bytes>(
        "tag",
        "http://example.org/tag",
        Cardinality::Scalar,
        XsdDatatype::HexBinary,
    ),
    Field::literal::<u64>(
        "total",
        "http://example.org/total",
        Cardinality::Scalar,
        XsdDatatype::UnsignedLong,
    ),
    Field::literal::<i64>(
        "count",
        "http://example.org/count",
        Cardinality::Scalar,
        XsdDatatype::Int,
    ),
];

const ASSIGNMENTS: &[(&str, u32)] = &[
    ("temperature", 1),
    ("exposure", 2),
    ("level", 4),
    ("label", 5),
    ("load", 6),
    ("flag", 7),
    ("tag", 8),
    ("total", 9),
    ("count", 10),
];

/// Every admitted kind round-trips as its canonical term under the declared
/// mapping, including the largest unsigned 64-bit value, a scaled decimal, an
/// enum IRI, a table text, and a present zero distinct from an absent value.
#[test]
fn the_admitted_rdf_domain_round_trips() {
    let layout = layout();
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([7; 16])).expect("allocated");
    let terms = [
        ("temperature", 0, literal("-40", XsdDatatype::Short)),
        ("temperature", 1, literal("0", XsdDatatype::Short)),
        ("exposure", 0, literal("65535", XsdDatatype::UnsignedShort)),
        ("exposure", 1, literal("0", XsdDatatype::UnsignedShort)),
        ("level", 0, TermValue::Iri(format!("{EX}level/high"))),
        ("label", 0, literal("beta", XsdDatatype::String)),
        ("load", 0, literal("-12.3", XsdDatatype::Decimal)),
        ("flag", 0, literal("true", XsdDatatype::Boolean)),
        ("tag", 0, literal("00FF", XsdDatatype::HexBinary)),
        (
            "total",
            0,
            literal("18446744073709551615", XsdDatatype::UnsignedLong),
        ),
        ("count", 0, literal("-2147483648", XsdDatatype::Int)),
    ];
    for (name, index, term) in &terms {
        binding
            .write(&mut image, name, *index, Some(term), TermFidelity::Exact)
            .expect("an admitted canonical term");
    }
    let present = literal("-12", XsdDatatype::Short);
    binding
        .write(
            &mut image,
            "temperature",
            2,
            Some(&present),
            TermFidelity::Exact,
        )
        .expect("a present governed element");
    assert_eq!(
        binding.read(&image, "temperature", 2).expect("readable"),
        Some(present)
    );
    binding
        .write(&mut image, "temperature", 2, None, TermFidelity::Exact)
        .expect("a governed field can be absent");
    for (name, index, term) in &terms {
        assert_eq!(
            binding
                .read(&image, name, *index)
                .expect("readable")
                .as_ref(),
            Some(term)
        );
    }
    assert_eq!(
        binding.read(&image, "temperature", 2).expect("readable"),
        None
    );
    assert_eq!(image.as_bytes()[21..29], [0xff; 8]);
    purrdf_testkit::assert_golden!("layout_terms_40.hex", &hex_dump(image.as_bytes()));
}

/// `"+02"^^xsd:int` is declined when exact term fidelity is required and
/// leaves the image unchanged; stored by value it reads back as `"2"`. The
/// canonical neighbour is accepted under exact fidelity.
#[test]
fn a_noncanonical_lexical_form_is_kept_by_value_or_declined() {
    let layout = layout();
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([7; 16])).expect("allocated");
    let before = image.as_bytes().to_vec();
    let plus = literal("+02", XsdDatatype::Int);
    let declined = binding.write(&mut image, "count", 0, Some(&plus), TermFidelity::Exact);
    assert!(matches!(
        declined,
        Err(LayoutTermError::Value {
            field: "count",
            cause: ValueError::LexicalIdentity
        })
    ));
    assert_eq!(image.as_bytes(), before.as_slice());
    binding
        .write(&mut image, "count", 0, Some(&plus), TermFidelity::Value)
        .expect("the value of a lexical form in the lexical space");
    assert_eq!(
        binding.read(&image, "count", 0).expect("readable"),
        Some(literal("2", XsdDatatype::Int))
    );
    binding
        .write(
            &mut image,
            "count",
            0,
            Some(&literal("2", XsdDatatype::Int)),
            TermFidelity::Exact,
        )
        .expect("the canonical neighbour");
    let lower = literal("00ff", XsdDatatype::HexBinary);
    assert!(
        binding
            .write(&mut image, "tag", 0, Some(&lower), TermFidelity::Exact)
            .is_err()
    );
    binding
        .write(&mut image, "tag", 0, Some(&lower), TermFidelity::Value)
        .expect("by value");
    assert_eq!(
        binding.read(&image, "tag", 0).expect("readable"),
        Some(literal("00FF", XsdDatatype::HexBinary))
    );
}

#[test]
fn a_negative_zero_unsigned_is_zero_by_value_and_refused_exactly() {
    let layout = layout();
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([7; 16])).expect("allocated");
    binding
        .write(
            &mut image,
            "exposure",
            0,
            Some(&literal("46", XsdDatatype::UnsignedShort)),
            TermFidelity::Exact,
        )
        .expect("a nonzero exposure");
    let before = image.as_bytes().to_vec();
    let negative_zero = literal("-0", XsdDatatype::UnsignedShort);
    let declined = binding.write(
        &mut image,
        "exposure",
        0,
        Some(&negative_zero),
        TermFidelity::Exact,
    );
    assert!(matches!(
        declined,
        Err(LayoutTermError::Value {
            field: "exposure",
            cause: ValueError::LexicalIdentity
        })
    ));
    assert_eq!(image.as_bytes(), before.as_slice());
    binding
        .write(
            &mut image,
            "exposure",
            0,
            Some(&negative_zero),
            TermFidelity::Value,
        )
        .expect("negative zero is zero by value");
    assert_eq!(
        binding.read(&image, "exposure", 0).expect("readable"),
        Some(literal("0", XsdDatatype::UnsignedShort))
    );
}

/// Terms outside the layout's domain are refused without changing a byte,
/// and their neighbours inside it are accepted.
#[test]
fn terms_outside_the_domain_are_refused() {
    let layout = layout();
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([7; 16])).expect("allocated");
    let cases = [
        (
            "load",
            literal("1.25", XsdDatatype::Decimal),
            literal("1.2", XsdDatatype::Decimal),
        ),
        (
            "load",
            literal("204.8", XsdDatatype::Decimal),
            literal("204.7", XsdDatatype::Decimal),
        ),
        (
            "level",
            TermValue::Iri(format!("{EX}level/medium")),
            TermValue::Iri(format!("{EX}level/low")),
        ),
        (
            "label",
            literal("gamma", XsdDatatype::String),
            literal("alpha", XsdDatatype::String),
        ),
        (
            "exposure",
            literal("1", XsdDatatype::Short),
            literal("1", XsdDatatype::UnsignedShort),
        ),
        (
            "tag",
            literal("00", XsdDatatype::HexBinary),
            literal("0001", XsdDatatype::HexBinary),
        ),
    ];
    for (name, refused, admitted) in cases {
        let before = image.as_bytes().to_vec();
        assert!(
            binding
                .write(&mut image, name, 0, Some(&refused), TermFidelity::Value)
                .is_err(),
            "{name} admitted {refused:?}"
        );
        assert_eq!(image.as_bytes(), before.as_slice());
        binding
            .write(&mut image, name, 0, Some(&admitted), TermFidelity::Exact)
            .expect("the neighbouring term");
    }
}

/// A binding is refused for a floating-point datatype, an integer datatype
/// that cannot hold every stored value and a cardinality that disagrees
/// with the presence map. The neighbouring declarations bind.
#[test]
fn bindings_outside_the_domain_are_refused() {
    let layout = layout();
    let refused: [(Field<'static>, u32); 3] = [
        (
            Field::literal::<f64>(
                "load",
                "http://example.org/load",
                Cardinality::Scalar,
                XsdDatatype::Double,
            ),
            6,
        ),
        (
            Field::literal::<u64>(
                "exposure",
                "http://example.org/exposure",
                Cardinality::Scalar,
                XsdDatatype::UnsignedByte,
            ),
            2,
        ),
        (
            Field::literal::<i64>(
                "temperature",
                "http://example.org/temperature",
                Cardinality::Scalar,
                XsdDatatype::Short,
            ),
            1,
        ),
    ];
    for (declared, id) in refused {
        let fields = [declared];
        let mapping = Mapping::new("http://example.org/Reading", &fields).expect("valid mapping");
        let error = LayoutBinding::new(&mapping, &layout, &[(declared.name, id)])
            .expect_err("outside the layout domain");
        assert!(
            matches!(error, LayoutTermError::Binding { .. }),
            "{error:?}"
        );
    }
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("the neighbouring declarations");
}

/// A scaled field with one unsigned 64-bit count and a reference table, for
/// the scale and table-value boundaries.
fn scaled_layout(table_value: &[u8]) -> SharedLayout {
    let scaled = |id: u32, name: &str, bits: u8, exponent: i8| {
        FieldSpec::new(
            id,
            name.to_owned(),
            KindSpec::Scaled {
                bits,
                signed: false,
                exponent,
                unit: "http://example.org/unit/count".to_owned(),
            },
            None,
        )
    };
    let spec = LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                scaled(1, "big", 64, 20),
                scaled(2, "small", 8, -39),
                FieldSpec::new(
                    3,
                    "label".to_owned(),
                    KindSpec::Reference { bits: 1, table: 1 },
                    None,
                ),
            ],
            records: vec![],
            dictionaries: vec![],
            tables: vec![TableSpec {
                id: 1,
                name: "labels".to_owned(),
                values: vec![table_value.to_vec()],
            }],
        },
        physical: PhysicalSpec {
            size: 10,
            placements: vec![place(1, 0), place(2, 64), place(3, 72)],
            reserved: vec![],
        },
    };
    Layout::compile_shared(spec).expect("the declaration compiles")
}

const SCALED_FIELDS: &[Field<'static>] = &[
    Field::literal::<String>(
        "big",
        "http://example.org/big",
        Cardinality::Scalar,
        XsdDatatype::Decimal,
    ),
    Field::literal::<String>(
        "small",
        "http://example.org/small",
        Cardinality::Scalar,
        XsdDatatype::Decimal,
    ),
    Field::literal::<String>(
        "label",
        "http://example.org/label",
        Cardinality::Scalar,
        XsdDatatype::String,
    ),
];

const SCALED_ASSIGNMENTS: &[(&str, u32)] = &[("big", 1), ("small", 2), ("label", 3)];

/// The decimal scale is applied before the count narrows: the largest 64-bit
/// count at exponent 20 and a zero at exponent -39 both write and read back,
/// and a reference table entry that is not XML-character text is refused
/// where an ordinary entry is bound.
#[test]
fn a_scale_is_applied_before_the_count_narrows() {
    let layout = scaled_layout(b"alpha");
    let mapping = Mapping::new("http://example.org/Scaled", SCALED_FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, SCALED_ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([3; 16])).expect("allocated");
    for (field, text) in [
        ("big", "1844674407370955161500000000000000000000"),
        ("small", "0"),
    ] {
        let term = literal(text, XsdDatatype::Decimal);
        binding
            .write(&mut image, field, 0, Some(&term), TermFidelity::Exact)
            .expect("a whole count at the field's scale");
        assert_eq!(
            binding.read(&image, field, 0).expect("readable"),
            Some(term)
        );
    }
    let fractional = literal("1.5", XsdDatatype::Decimal);
    assert!(
        binding
            .write(&mut image, "big", 0, Some(&fractional), TermFidelity::Exact)
            .is_err(),
        "a count below one unit is not whole"
    );
    let refused = scaled_layout(&[0]);
    let error = LayoutBinding::new(&mapping, &refused, SCALED_ASSIGNMENTS)
        .expect_err("a NUL entry is not an xsd:string");
    assert!(
        matches!(error, LayoutTermError::Binding { .. }),
        "{error:?}"
    );
}

/// A decimal field with exponent -1 admits only the canonical spelling under
/// exact fidelity: `-0`, a trailing zero and a plus sign are refused there and
/// accepted by value, and every read is the canonical spelling of the count.
#[test]
fn a_decimal_spelling_is_canonical_under_exact_fidelity() {
    let layout = layout();
    let mapping = Mapping::new("http://example.org/Reading", FIELDS).expect("valid mapping");
    let binding = LayoutBinding::new(&mapping, &layout, ASSIGNMENTS).expect("bindable");
    let mut image =
        StateImage::new(SharedLayout::clone(&layout), InstanceId([5; 16])).expect("allocated");
    for spelling in ["-0", "1.50", "0.0"] {
        let term = literal(spelling, XsdDatatype::Decimal);
        assert!(
            matches!(
                binding.write(&mut image, "load", 0, Some(&term), TermFidelity::Exact),
                Err(LayoutTermError::Value {
                    field: "load",
                    cause: ValueError::LexicalIdentity
                })
            ),
            "{spelling} is not canonical"
        );
    }
    for (spelling, canonical) in [("-0", "0"), ("1.50", "1.5"), ("+1.5", "1.5"), ("-0.0", "0")] {
        binding
            .write(
                &mut image,
                "load",
                0,
                Some(&literal(spelling, XsdDatatype::Decimal)),
                TermFidelity::Value,
            )
            .expect("admitted by value");
        assert_eq!(
            binding.read(&image, "load", 0).expect("readable"),
            Some(literal(canonical, XsdDatatype::Decimal)),
            "{spelling} reads canonically"
        );
    }
}
