// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Execute independent spatial probes beside the native byte digest.

#[path = "fixtures.rs"]
mod fixtures;

use std::fmt::Write as _;
use std::sync::Arc;

use fixtures::{CARTESIAN, Expected, PAIRS};
use purrdf_core::{RdfDataset, SparqlRequest, SparqlResult, TermValue, datatype, vocab::ogc};
use purrdf_geo::{
    AxisOrder, CoordinateOperation, Crs, GeoError, GeoProfile, GeoTerm, GeoVocab, GeoVocabBuilder,
    GeographicReference, OperationChain, Rat, RelationFamily,
    functions::{self, GeofFunction},
    operation::{CoordinateUnit, OperationModel, OperationReference},
    relation::{self, GeoIndex, GeoIndexConfig, GraphSelector},
};
use purrdf_sparql_eval::{
    AggregateRegistry, ExtensionEnv, NativeSparqlEngine, PropertyFunctionRegistry, QueryOptions,
    UserFunctionRegistry,
};
use purrdf_testkit::cases::{CaseRecord, Grade, Pin, RowUnit, SliceRecord, Source, pin, token};

const CART: &str = "http://example.org/cartesian/";
const FUNCTION: &str = "http://example.org/function/";
const VOCABULARY: &str = "geo/ogc-vocabulary";
const DATATYPE: &str = "geo/ogc-datatype";
const SCALAR: &str = "geo/ogc-scalar";
const TOPOLOGY: &str = "geo/ogc-topology";
const REWRITE: &str = "geo/ogc-rewrite";

#[derive(Clone, Copy)]
enum Oracle {
    Annex,
    Jts,
    Geos,
    Proj,
    Cities,
}

impl Oracle {
    fn source(self, profile: &'static str) -> Source<'static> {
        let (origin, revision) = match self {
            Self::Annex => ("Local probe from OGC GeoSPARQL 1.1 Annex A", "OGC 22-047r1"),
            Self::Jts => ("JTS TestRelate", "6e95fe82feb986a7aa657f4ffa406d8c290af509"),
            Self::Geos => ("Local geometry pair, GEOS relate", "GEOS 3.15.1"),
            Self::Proj => ("OGC coordinate examples and PROJ", "PROJ 9.9.0"),
            Self::Cities => (
                "Natural Earth, PROJ 9.9.0 geod",
                "f1890d9f152c896d250a77557a5751a93d494776",
            ),
        };
        Source {
            origin,
            root: "crates/geo/examples/geo_digest",
            revision,
            profile,
        }
    }
}

struct Report {
    manifest: Pin,
    failed: usize,
}

impl Report {
    fn new() -> Self {
        for (slice, unit) in [
            (VOCABULARY, "asserted pattern"),
            (DATATYPE, "validation or refusal"),
            (SCALAR, "geographic query"),
            (TOPOLOGY, "Cartesian query"),
            (REWRITE, "rewritten pattern"),
        ] {
            SliceRecord::rust(
                slice,
                super::ROW,
                unit,
                "Annex A test",
                RowUnit::Apart,
                env!("CARGO_PKG_VERSION"),
            )
            .emit();
        }
        let root = purrdf_testkit::paths::workspace_root!();
        Self {
            manifest: pin(&root.join("crates/geo/examples/geo_digest/fixtures.rs")),
            failed: 0,
        }
    }

    fn case(&self, slice: &str, test: &str, id: &str, oracle: Oracle) -> CaseRecord {
        let (profile, kind) = match slice {
            VOCABULARY => ("GeoSPARQL 1.1 asserted RDF", "ASK"),
            DATATYPE => ("GeoSPARQL 1.1 default CRS84", "geometry API"),
            SCALAR => ("GeoSPARQL 1.1 WGS84 and inverse Web Mercator", "SELECT"),
            TOPOLOGY => ("GeoSPARQL 1.1 Cartesian WKT", "SELECT"),
            REWRITE => ("GeoSPARQL 1.1 Cartesian default geometries", "ASK"),
            _ => unreachable!("declared slices"),
        };
        CaseRecord::new(slice, &oracle.source(profile), &self.manifest, id)
            .kind(kind)
            .group(test)
    }

    fn record(&mut self, record: CaseRecord, observed: &str, agrees: bool, expected: &str) {
        let mut record = record.observed(token(observed));
        if !agrees {
            self.failed += 1;
            eprintln!(
                "{} {} expected {expected}, observed {observed}",
                record.slice, record.id
            );
            record = record.graded(Grade::Fail, format!("expected {expected}"));
        }
        record.emit();
    }
}

struct Queries<'a> {
    data: &'a RdfDataset,
    engine: &'a NativeSparqlEngine,
    options: QueryOptions<'a, 'a>,
    prefixes: &'a str,
}

impl Queries<'_> {
    fn check(&self, report: &mut Report, record: CaseRecord, body: &str, expected: &Expected) {
        let query = format!("{} {body}", self.prefixes);
        let request = SparqlRequest {
            query: &query,
            base_iri: None,
            substitutions: &[],
        };
        let result = self
            .engine
            .query_with_options_view(self.data, request, &self.options);
        let (observed, agrees) = match result {
            Ok(SparqlResult::Boolean(answer)) if record.kind == "ASK" => (
                answer.to_string(),
                matches!(expected, Expected::Truth(want) if *want == answer),
            ),
            Ok(SparqlResult::Solutions {
                variables, rows, ..
            }) if record.kind == "SELECT"
                && variables == ["v"]
                && rows.len() == 1
                && rows[0].len() == 1 =>
            {
                grade_cell(rows[0][0].as_ref(), expected)
            }
            Ok(_) => ("unexpected result shape".to_owned(), false),
            Err(error) => {
                eprintln!("{} failed for {query}", error.message);
                (format!("refused:{}", error.code), false)
            }
        };
        report.record(record, &observed, agrees, &format!("{expected:?}"));
    }
}

fn grade_cell(cell: Option<&TermValue>, expected: &Expected) -> (String, bool) {
    let Some(term) = cell else {
        return ("unbound".to_owned(), matches!(expected, Expected::Unbound));
    };
    let TermValue::Literal {
        lexical_form,
        datatype: iri,
        language: None,
        direction: None,
    } = term
    else {
        return (format!("unexpected:{term:?}"), false);
    };
    let agrees = match *expected {
        Expected::Truth(value) => {
            iri == datatype::XSD_BOOLEAN && lexical_form == if value { "true" } else { "false" }
        }
        Expected::Crs84 => iri == datatype::XSD_ANY_URI && lexical_form == ogc::CRS84,
        Expected::Double { value, tolerance } => {
            iri == datatype::XSD_DOUBLE
                && lexical_form
                    .parse::<f64>()
                    .is_ok_and(|actual| (actual - value).abs() <= tolerance)
        }
        Expected::Unbound => false,
    };
    let observed = match iri.as_str() {
        datatype::XSD_BOOLEAN => format!("boolean:{lexical_form}"),
        // The outcome tokenizer splits uppercase words. Keep a numeric
        // exponent attached to its mantissa and preserve its sign.
        datatype::XSD_DOUBLE => {
            let number = lexical_form.to_ascii_lowercase().replace("e+", "e");
            format!("double:{number}")
        }
        datatype::XSD_ANY_URI if lexical_form == ogc::CRS84 => "uri:crs84".to_owned(),
        _ => format!("unexpected:{iri}={lexical_form}"),
    };
    (observed, agrees)
}

fn geographic_profile() -> GeoProfile {
    let mut profile = GeoProfile::standard();
    let wgs84 = GeographicReference::wgs84();
    profile
        .register_reference(
            Crs::new(ogc::EPSG4326).expect("4326 IRI"),
            wgs84.clone().with_axes(AxisOrder::LatLon),
        )
        .expect("latitude-first registration");
    let inverse = CoordinateOperation::compile(
        OperationReference {
            realization: purrdf_hash::hex::Digest32::new([7; 32]),
            unit: CoordinateUnit::Metres,
            swapped_axes: false,
        },
        OperationReference {
            realization: wgs84.id().digest(),
            unit: CoordinateUnit::Degrees,
            swapped_axes: false,
        },
        OperationModel::MercatorToGeographic {
            radius: Rat::from_i64(6_378_137),
            eccentricity_squared: Rat::zero(),
            square_domain: true,
        },
    )
    .expect("spherical Mercator inverse");
    profile
        .register_operation(
            Crs::new("http://example.org/inverse").expect("operation IRI"),
            Crs::new(fixtures::MERCATOR).expect("projected IRI"),
            Crs::new(ogc::CRS84).expect("target IRI"),
            OperationChain::compile(vec![inverse]).expect("one-step chain"),
        )
        .expect("register inverse");
    profile
}

fn check_datatypes(report: &mut Report) {
    let crs = Crs::new(ogc::CRS84).expect("CRS84 IRI");
    for (id, text, valid) in [
        ("wkt-parser", fixtures::GOOD_WKT, true),
        ("wkt-parser-incomplete", fixtures::BAD_WKT, false),
    ] {
        let value = purrdf_geo::wkt::parse(text, &crs);
        let record = report.case(DATATYPE, "A.17", id, Oracle::Annex);
        let observed = match value {
            Ok(_) => "accepted".to_owned(),
            Err(error) if matches!(error.original(), GeoError::WktSyntax(_)) => {
                "refused:geo-wkt-syntax".to_owned()
            }
            Err(error) => format!("refused:{error}"),
        };
        let expected = if valid {
            "accepted"
        } else {
            "refused:geo-wkt-syntax"
        };
        let agrees = observed == expected;
        report.record(record, &observed, agrees, expected);
    }

    let target = TermValue::iri(ogc::CRS84);
    let other = TermValue::typed_literal(fixtures::GOOD_WKT, ogc::geo::WKT_LITERAL);
    for (test, id, lexical, operation, second, expected) in [
        (
            "A.14",
            "missing-projection",
            fixtures::PROJECTED,
            GeofFunction::Transform,
            &target,
            fixtures::MERCATOR,
        ),
        (
            "A.19",
            "undeclared-axes",
            fixtures::AXIS_POINT,
            GeofFunction::MetricDistance,
            &other,
            ogc::EPSG4326,
        ),
    ] {
        let first = TermValue::typed_literal(lexical, ogc::geo::WKT_LITERAL);
        let result = functions::compute(operation, &GeoVocab::standard(), &[&first, second]);
        let (observed, agrees) = match result {
            Err(error) => match error.original() {
                GeoError::UnregisteredCrs(iri) if iri == expected => {
                    ("refused:unregistered-crs".to_owned(), true)
                }
                _ => (format!("refused:{error}"), false),
            },
            Ok(value) => (format!("accepted:{value:?}"), false),
        };
        let record = report.case(DATATYPE, test, id, Oracle::Annex);
        report.record(
            record,
            &observed,
            agrees,
            &format!("unregistered CRS {expected}"),
        );
    }
}

fn geographic(report: &mut Report, engine: &NativeSparqlEngine, data: &RdfDataset, prefixes: &str) {
    let profile = geographic_profile();
    let queries = Queries {
        data,
        engine,
        options: QueryOptions::EMPTY.with_geo(&profile),
        prefixes,
    };
    for (test, id, pattern) in fixtures::PATTERNS {
        let record = report.case(VOCABULARY, test, id, Oracle::Annex);
        queries.check(
            report,
            record,
            &format!("ASK {{ {pattern} }}"),
            &Expected::Truth(true),
        );
    }
    for case in fixtures::SCALARS {
        let oracle = match case.id {
            "natural-earth-london-paris" => Oracle::Cities,
            "latitude-first" | "projected-longitude" | "transformed-srid" => Oracle::Proj,
            _ => Oracle::Annex,
        };
        let record = report.case(SCALAR, case.test, case.id, oracle);
        let query = format!("SELECT ({} AS ?v) WHERE {{}}", case.expression);
        queries.check(report, record, &query, &case.expected);
    }
}

fn cartesian(report: &mut Report, engine: &NativeSparqlEngine, data: &RdfDataset, prefixes: &str) {
    let plane = Crs::new("http://example.org/plane").expect("planar IRI");
    let vocab = GeoVocabBuilder::new(CART, FUNCTION, plane.clone(), plane)
        .expect("Cartesian namespaces")
        .build();
    let config = GeoIndexConfig::new(
        vec![TermValue::iri(vocab.term(GeoTerm::AsWkt))],
        GraphSelector::Any,
    )
    .expect("one serialization in the Cartesian index");
    let index = Arc::new(GeoIndex::from_dataset(data, &vocab, &config).expect("valid WKT"));
    let mut relations = PropertyFunctionRegistry::new();
    relation::register(&mut relations, &vocab, &index, &RelationFamily::ALL)
        .expect("three families");
    let env = ExtensionEnv::new(
        purrdf_sparql_algebra::ParserOptions::default(),
        relations,
        AggregateRegistry::EMPTY,
    )
    .expect("registered relation IRIs");
    let mut functions = UserFunctionRegistry::default();
    functions::register(&mut functions, &vocab);
    let bound = engine
        .bind_functions(functions, &env)
        .expect("native functions");
    let queries = Queries {
        data,
        engine,
        options: QueryOptions::EMPTY.with_env(&env).with_functions(&bound),
        prefixes,
    };
    let record = report.case(TOPOLOGY, "A.46", "jts-pa-3-interior-mask", Oracle::Jts);
    queries.check(
        report,
        record,
        fixtures::INTERIOR_MASK_ON_BORDER,
        &Expected::Truth(false),
    );
    for pair in PAIRS {
        let oracle = if pair.id.starts_with("jts-") {
            Oracle::Jts
        } else {
            Oracle::Geos
        };
        let args = format!(
            "ex:{}Geometry cart:asWKT ?a . ex:{}Geometry cart:asWKT ?b",
            pair.left, pair.right
        );
        let query = format!(
            "SELECT (op:relate(?a,?b,\"{}\") AS ?v) WHERE {{ {args} }}",
            pair.matrix
        );
        let record = report.case(TOPOLOGY, "A.46", pair.id, oracle);
        queries.check(report, record, &query, &Expected::Truth(true));
        for (names, answer) in [(pair.positive, true), (pair.negative, false)] {
            for name in names.split_whitespace() {
                let (scalar, rewrite) = match &name[..2] {
                    "sf" => ("A.47", "A.53"),
                    "eh" => ("A.48", "A.54"),
                    "rc" => ("A.49", "A.55"),
                    _ => panic!("unknown relation {name}"),
                };
                let id = format!("{}-{name}", pair.id);
                let expected = Expected::Truth(answer);
                let record = report.case(TOPOLOGY, scalar, &id, oracle);
                let query = format!("SELECT (op:{name}(?a,?b) AS ?v) WHERE {{ {args} }}");
                queries.check(report, record, &query, &expected);

                let record = report.case(REWRITE, rewrite, &id, oracle);
                let query = format!("ASK {{ ex:{} cart:{name} ex:{} }}", pair.left, pair.right);
                queries.check(report, record, &query, &expected);
            }
        }
    }
}

pub(super) fn run() {
    let mut report = Report::new();
    let prefixes = format!(
        "PREFIX ex: <http://example.org/> PREFIX geo: <{}> PREFIX geof: <{}> PREFIX cart: <{CART}> PREFIX op: <{FUNCTION}>",
        ogc::geo::NS,
        ogc::geof::NS,
    );
    let mut turtle = format!("{prefixes}\n{}", fixtures::ASSERTED);
    for (name, wkt) in CARTESIAN {
        writeln!(turtle, "ex:{name} cart:hasDefaultGeometry ex:{name}Geometry . ex:{name}Geometry cart:asWKT \"{wkt}\"^^cart:wktLiteral .").expect("write fixture");
    }
    let data =
        purrdf_rdf::parse_dataset(turtle.as_bytes(), "text/turtle", None).expect("valid dataset");
    let engine = NativeSparqlEngine::new();
    check_datatypes(&mut report);
    geographic(&mut report, &engine, &data, &prefixes);
    cartesian(&mut report, &engine, &data, &prefixes);
    assert_eq!(report.failed, 0, "spatial probe disagreements");
}
