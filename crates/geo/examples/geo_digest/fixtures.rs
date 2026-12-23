// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GeoSPARQL 1.1 inputs and independent expectations. Source pins and
//! reference commands are in the GeoSPARQL conformance guide.

pub(super) const ASSERTED: &str = r#"
ex:place a geo:Feature, geo:SpatialObject ;
    geo:hasSize ex:measure ;
    geo:hasMetricSize 1.0 ;
    geo:hasLength ex:measure ;
    geo:hasMetricLength 1.0 ;
    geo:hasPerimeterLength ex:measure ;
    geo:hasMetricPerimeterLength 1.0 ;
    geo:hasArea ex:measure ;
    geo:hasMetricArea 1.0 ;
    geo:hasVolume ex:measure ;
    geo:hasMetricVolume 1.0 ;
    geo:sfEquals ex:sfEquals ;
    geo:sfDisjoint ex:sfDisjoint ;
    geo:sfTouches ex:sfTouches ;
    geo:sfIntersects ex:sfIntersects ;
    geo:sfOverlaps ex:sfOverlaps ;
    geo:sfWithin ex:sfWithin ;
    geo:sfContains ex:sfContains ;
    geo:sfCrosses ex:sfCrosses ;
    geo:ehEquals ex:ehEquals ;
    geo:ehDisjoint ex:ehDisjoint ;
    geo:ehMeet ex:ehMeet ;
    geo:ehOverlap ex:ehOverlap ;
    geo:ehInside ex:ehInside ;
    geo:ehContains ex:ehContains ;
    geo:ehCoveredBy ex:ehCoveredBy ;
    geo:ehCovers ex:ehCovers ;
    geo:rcc8eq ex:rcc8eq ;
    geo:rcc8dc ex:rcc8dc ;
    geo:rcc8ec ex:rcc8ec ;
    geo:rcc8po ex:rcc8po ;
    geo:rcc8ntpp ex:rcc8ntpp ;
    geo:rcc8ntppi ex:rcc8ntppi ;
    geo:rcc8tpp ex:rcc8tpp ;
    geo:rcc8tppi ex:rcc8tppi ;
    geo:hasGeometry ex:shape ;
    geo:hasDefaultGeometry ex:shape ;
    geo:hasCentroid ex:centre ;
    geo:hasBoundingBox ex:bounds ;
    geo:hasSpatialResolution ex:measure .
ex:places a geo:FeatureCollection, geo:SpatialObjectCollection .
ex:shape a geo:Geometry ;
    geo:dimension 0 ;
    geo:coordinateDimension 2 ;
    geo:spatialDimension 2 ;
    geo:hasSpatialResolution ex:measure ;
    geo:hasMetricSpatialResolution 1.0 ;
    geo:hasSpatialAccuracy ex:measure ;
    geo:hasMetricSpatialAccuracy 1.0 ;
    geo:isEmpty false ;
    geo:isSimple true ;
    geo:hasSerialization "POINT(-83.38 33.95)"^^geo:wktLiteral ;
    geo:asWKT "POINT(-83.38 33.95)"^^geo:wktLiteral ;
    geo:asGeoJSON '{"type":"Point","coordinates":[-83.38,33.95]}'^^geo:geoJSONLiteral .
ex:shapes a geo:GeometryCollection .
"#;

/// One bound graph pattern per vocabulary test. Keep asserted triples
/// separate from the Cartesian index used for query rewriting.
pub(super) const PATTERNS: &[(&str, &str, &str)] = &[
    ("A.2", "spatial-object", "ex:place a geo:SpatialObject"),
    ("A.3", "feature", "ex:place a geo:Feature"),
    (
        "A.4",
        "spatial-objects",
        "ex:places a geo:SpatialObjectCollection",
    ),
    ("A.5", "features", "ex:places a geo:FeatureCollection"),
    (
        "A.6",
        "measures",
        "ex:place geo:hasSize ex:measure ; geo:hasMetricSize 1.0 ; geo:hasLength ex:measure ; geo:hasMetricLength 1.0 ; geo:hasPerimeterLength ex:measure ; geo:hasMetricPerimeterLength 1.0 ; geo:hasArea ex:measure ; geo:hasMetricArea 1.0 ; geo:hasVolume ex:measure ; geo:hasMetricVolume 1.0",
    ),
    (
        "A.7",
        "sf-predicates",
        "ex:place geo:sfEquals ex:sfEquals . ex:place geo:sfDisjoint ex:sfDisjoint . ex:place geo:sfTouches ex:sfTouches . ex:place geo:sfIntersects ex:sfIntersects . ex:place geo:sfOverlaps ex:sfOverlaps . ex:place geo:sfWithin ex:sfWithin . ex:place geo:sfContains ex:sfContains . ex:place geo:sfCrosses ex:sfCrosses",
    ),
    (
        "A.8",
        "eh-predicates",
        "ex:place geo:ehEquals ex:ehEquals . ex:place geo:ehDisjoint ex:ehDisjoint . ex:place geo:ehMeet ex:ehMeet . ex:place geo:ehOverlap ex:ehOverlap . ex:place geo:ehInside ex:ehInside . ex:place geo:ehContains ex:ehContains . ex:place geo:ehCoveredBy ex:ehCoveredBy . ex:place geo:ehCovers ex:ehCovers",
    ),
    (
        "A.9",
        "rcc8-predicates",
        "ex:place geo:rcc8eq ex:rcc8eq . ex:place geo:rcc8dc ex:rcc8dc . ex:place geo:rcc8ec ex:rcc8ec . ex:place geo:rcc8po ex:rcc8po . ex:place geo:rcc8ntpp ex:rcc8ntpp . ex:place geo:rcc8ntppi ex:rcc8ntppi . ex:place geo:rcc8tpp ex:rcc8tpp . ex:place geo:rcc8tppi ex:rcc8tppi",
    ),
    ("A.10", "geometry", "ex:shape a geo:Geometry"),
    ("A.11", "geometries", "ex:shapes a geo:GeometryCollection"),
    (
        "A.12",
        "feature-properties",
        "ex:place geo:hasGeometry ex:shape ; geo:hasDefaultGeometry ex:shape ; geo:hasLength ex:measure ; geo:hasArea ex:measure ; geo:hasVolume ex:measure ; geo:hasCentroid ex:centre ; geo:hasBoundingBox ex:bounds ; geo:hasSpatialResolution ex:measure",
    ),
    (
        "A.13",
        "geometry-properties",
        r#"ex:shape geo:dimension 0 ; geo:coordinateDimension 2 ; geo:spatialDimension 2 ; geo:hasSpatialResolution ex:measure ; geo:hasMetricSpatialResolution 1.0 ; geo:hasSpatialAccuracy ex:measure ; geo:hasMetricSpatialAccuracy 1.0 ; geo:isEmpty false ; geo:isSimple true ; geo:hasSerialization "POINT(-83.38 33.95)"^^geo:wktLiteral"#,
    ),
    (
        "A.21",
        "as-wkt",
        r#"ex:shape geo:asWKT "POINT(-83.38 33.95)"^^geo:wktLiteral"#,
    ),
    (
        "A.31",
        "as-geojson",
        r#"ex:shape geo:asGeoJSON '{"type":"Point","coordinates":[-83.38,33.95]}'^^geo:geoJSONLiteral"#,
    ),
];

pub(super) const CARTESIAN: &[(&str, &str)] = &[
    ("west", "POLYGON((0 0,4 0,4 4,0 4,0 0))"),
    ("east", "POLYGON((5 0,9 0,9 4,5 4,5 0))"),
    ("meet", "POLYGON((4 0,8 0,8 4,4 4,4 0))"),
    ("overlap", "POLYGON((2 2,6 2,6 6,2 6,2 2))"),
    ("inside", "POLYGON((1 1,3 1,3 3,1 3,1 1))"),
    ("edge", "POLYGON((0 1,2 1,2 3,0 3,0 1))"),
    ("cross", "LINESTRING(-1 2,5 2)"),
    ("a", "POINT(20 20)"),
    ("b", "POINT(20 30)"),
    ("points", "MULTIPOINT((0 20),(40 20))"),
    ("border", "MULTIPOINT((0 20),(20 20))"),
    ("box", "POLYGON((20 40,20 0,60 0,60 40,20 40))"),
];

/// The interior intersection in the second point-area example disappears
/// when the second point moves to the boundary in the third example.
pub(super) const INTERIOR_MASK_ON_BORDER: &str = r#"
    SELECT (op:relate(?a,?b,"0F0FFF212") AS ?v) WHERE {
        ex:borderGeometry cart:asWKT ?a . ex:boxGeometry cart:asWKT ?b
    }
"#;

/// Both lists record explicit answers. An unlisted predicate makes no claim.
pub(super) struct Pair {
    pub id: &'static str,
    pub left: &'static str,
    pub right: &'static str,
    pub matrix: &'static str,
    pub positive: &'static str,
    pub negative: &'static str,
}

pub(super) const PAIRS: &[Pair] = &[
    Pair {
        id: "equals",
        left: "west",
        right: "west",
        matrix: "2FFF1FFF2",
        positive: "sfEquals ehEquals rcc8eq",
        negative: "sfDisjoint ehDisjoint rcc8dc",
    },
    Pair {
        id: "disjoint",
        left: "west",
        right: "east",
        matrix: "FF2FF1212",
        positive: "sfDisjoint ehDisjoint rcc8dc",
        negative: "sfEquals sfIntersects sfTouches sfCrosses sfWithin sfContains sfOverlaps ehEquals ehMeet ehOverlap ehCovers ehCoveredBy ehInside ehContains rcc8eq rcc8ec rcc8po rcc8tppi rcc8tpp rcc8ntpp rcc8ntppi",
    },
    Pair {
        id: "meet",
        left: "west",
        right: "meet",
        matrix: "FF2F11212",
        positive: "sfTouches ehMeet rcc8ec",
        negative: "sfOverlaps",
    },
    Pair {
        id: "overlap",
        left: "west",
        right: "overlap",
        matrix: "212101212",
        positive: "sfIntersects sfOverlaps ehOverlap rcc8po",
        negative: "sfTouches",
    },
    Pair {
        id: "inside",
        left: "inside",
        right: "west",
        matrix: "2FF1FF212",
        positive: "sfWithin ehInside rcc8ntpp",
        negative: "rcc8tpp",
    },
    Pair {
        id: "contains",
        left: "west",
        right: "inside",
        matrix: "212FF1FF2",
        positive: "sfContains ehContains rcc8ntppi",
        negative: "rcc8tppi",
    },
    Pair {
        id: "covered",
        left: "edge",
        right: "west",
        matrix: "2FF11F212",
        positive: "ehCoveredBy rcc8tpp",
        negative: "rcc8ntpp",
    },
    Pair {
        id: "covers",
        left: "west",
        right: "edge",
        matrix: "212F11FF2",
        positive: "ehCovers rcc8tppi",
        negative: "rcc8ntppi",
    },
    Pair {
        id: "cross",
        left: "cross",
        right: "west",
        matrix: "101FF0212",
        positive: "sfCrosses",
        negative: "sfTouches",
    },
    Pair {
        id: "jts-pp-1",
        left: "a",
        right: "a",
        matrix: "0FFFFFFF2",
        positive: "",
        negative: "sfDisjoint",
    },
    Pair {
        id: "jts-pp-2",
        left: "a",
        right: "b",
        matrix: "FF0FFF0F2",
        positive: "sfDisjoint",
        negative: "sfIntersects",
    },
    Pair {
        id: "jts-pa-2",
        left: "points",
        right: "box",
        matrix: "0F0FFF212",
        positive: "sfCrosses sfIntersects",
        negative: "sfTouches sfWithin",
    },
    Pair {
        id: "jts-pa-3",
        left: "border",
        right: "box",
        matrix: "F00FFF212",
        positive: "sfTouches sfIntersects",
        negative: "sfWithin sfCrosses",
    },
];

pub(super) const MERCATOR: &str = "http://www.opengis.net/def/crs/EPSG/0/3857";
pub(super) const PROJECTED: &str =
    "<http://www.opengis.net/def/crs/EPSG/0/3857> POINT(111319.49079327357 0)";
pub(super) const AXIS_POINT: &str =
    "<http://www.opengis.net/def/crs/EPSG/0/4326> POINT(33.95 -83.38)";
pub(super) const BAD_WKT: &str = "POINT(1";
pub(super) const GOOD_WKT: &str = "POINT(1 0)";

#[derive(Clone, Copy, Debug)]
pub(super) enum Expected {
    Truth(bool),
    Unbound,
    Crs84,
    Double { value: f64, tolerance: f64 },
}

pub(super) struct Scalar {
    pub id: &'static str,
    pub test: &'static str,
    pub expression: &'static str,
    pub expected: Expected,
}

pub(super) const SCALARS: &[Scalar] = &[
    Scalar {
        id: "natural-earth-london-paris",
        test: "A.14",
        expression: r#"geof:metricDistance("POINT(-0.118668 51.501941)"^^geo:wktLiteral,"POINT(2.352992 48.858092)"^^geo:wktLiteral)"#,
        expected: Expected::Double {
            value: 342_957.724_608_649_8,
            tolerance: 1e-6,
        },
    },
    Scalar {
        id: "projected-longitude",
        test: "A.14",
        expression: r#"geof:minX(geof:transform("<http://www.opengis.net/def/crs/EPSG/0/3857> POINT(111319.49079327357 0)"^^geo:wktLiteral, <http://www.opengis.net/def/crs/OGC/1.3/CRS84>))"#,
        expected: Expected::Double {
            value: 1.0,
            tolerance: 1e-10,
        },
    },
    Scalar {
        id: "transformed-srid",
        test: "A.15",
        expression: r#"geof:getSRID(geof:transform("<http://www.opengis.net/def/crs/EPSG/0/3857> POINT(111319.49079327357 0)"^^geo:wktLiteral, <http://www.opengis.net/def/crs/OGC/1.3/CRS84>))"#,
        expected: Expected::Crs84,
    },
    Scalar {
        id: "well-formed",
        test: "A.17",
        expression: r#"geof:isEmpty("POINT(1 0)"^^geo:wktLiteral)"#,
        expected: Expected::Truth(false),
    },
    Scalar {
        id: "malformed",
        test: "A.17",
        expression: r#"geof:isEmpty("POINT(1"^^geo:wktLiteral)"#,
        expected: Expected::Unbound,
    },
    Scalar {
        id: "default-crs",
        test: "A.18",
        expression: r#"geof:getSRID("POINT(-83.38 33.95)"^^geo:wktLiteral)"#,
        expected: Expected::Crs84,
    },
    Scalar {
        id: "explicit-crs",
        test: "A.18",
        expression: r#"geof:getSRID("<http://www.opengis.net/def/crs/OGC/1.3/CRS84> POINT(-83.38 33.95)"^^geo:wktLiteral)"#,
        expected: Expected::Crs84,
    },
    Scalar {
        id: "latitude-first",
        test: "A.19",
        expression: r#"geof:metricDistance("<http://www.opengis.net/def/crs/EPSG/0/4326> POINT(33.95 -83.38)"^^geo:wktLiteral,"POINT(-83.38 33.95)"^^geo:wktLiteral)"#,
        expected: Expected::Double {
            value: 0.0,
            tolerance: 0.0,
        },
    },
    Scalar {
        id: "empty-wkt",
        test: "A.20",
        expression: r#"geof:isEmpty(""^^geo:wktLiteral)"#,
        expected: Expected::Truth(true),
    },
    Scalar {
        id: "to-wkt",
        test: "A.22",
        expression: r#"geof:asWKT('{"type":"Point","coordinates":[1,2]}'^^geo:geoJSONLiteral) = "<http://www.opengis.net/def/crs/OGC/1.3/CRS84> POINT(1 2)"^^geo:wktLiteral"#,
        expected: Expected::Truth(true),
    },
    Scalar {
        id: "point-geojson",
        test: "A.28",
        expression: r#"geof:isEmpty('{"type":"Point","coordinates":[1,2]}'^^geo:geoJSONLiteral)"#,
        expected: Expected::Truth(false),
    },
    Scalar {
        id: "geojson-crs",
        test: "A.29",
        expression: r#"geof:getSRID('{"type":"Point","coordinates":[1,2]}'^^geo:geoJSONLiteral)"#,
        expected: Expected::Crs84,
    },
    Scalar {
        id: "empty-geojson",
        test: "A.30",
        expression: r#"geof:isEmpty(""^^geo:geoJSONLiteral)"#,
        expected: Expected::Truth(true),
    },
    Scalar {
        id: "to-geojson",
        test: "A.32",
        expression: r#"geof:asGeoJSON("POINT(1 2)"^^geo:wktLiteral) = '{"type":"Point","coordinates":[1,2]}'^^geo:geoJSONLiteral"#,
        expected: Expected::Truth(true),
    },
];
