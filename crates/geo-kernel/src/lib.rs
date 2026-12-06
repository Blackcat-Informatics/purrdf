// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic geometry, topology, metrics and indexes shared by every PurRDF host.
//! Coordinates retain their exact rational value; evaluator adapters live in
//! `purrdf-sparql-eval`.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/geo-kernel.html>

#![forbid(unsafe_code)]
#![deny(clippy::float_arithmetic)]

mod de9im;
mod error;
mod numerical;

pub mod atlas;
pub mod binding;
pub mod buffer;
pub mod carrier;
pub mod cells;
pub mod construct;
pub mod context;
pub mod determinism;
pub mod ellipsoidal;
pub mod exact;
pub mod geodesic;
pub mod geographic;
pub mod geojson;
pub mod geom;
pub mod index;
pub mod json;
pub mod measure;
pub mod metric;
pub mod operation;
pub mod prepared;
pub mod profile;
pub mod relations;
pub mod topology;
pub mod vocab;
pub mod wkt;

pub use binding::{
    GeoProfile, GeoQueryIdentity, LinearUnitBinding, OperationBinding, ReferenceBinding,
    standard_vocabulary,
};
pub use buffer::OffsetRegion;
pub use context::retained::RetainedBuilder as PreparedValuesBuilder;
pub use context::{
    MaterializedOutputReceipt, MetricContext, MetricWorkContinuation, MetricWorkObserver,
    NativeStorageProducer, PreparationBudget, PreparedSourceReceipt, Retained as PreparedValue,
    RetainedAllocationProducer, RetainedProductionFailure, RetainedValues as PreparedValues,
    retain_failure_with_storage, retain_produced_with_storage,
};
pub use de9im::{Dim, IntersectionMatrix, Pattern, Set, Slot};
pub use ellipsoidal::{GeometryMetricEstimate, GeometryMetricLaw};
pub use error::ContextConfigError;
pub use error::DistanceSupportStage;
pub use error::EdgeQuotientOperation;
pub use error::GeoIndexAdmissionReason;
pub use error::GeodesicEdgeConsumer;
pub use error::ImageTargetReason;
pub use error::MembershipInput;
pub use error::OutputReceiptReason;
pub use error::PolynomialInputError;
pub use error::PreparationPhase;
pub use error::PreparedEdgeRequirement;
pub use error::ReferenceMismatchReason;
pub use error::WrittenTangentReason;
pub use error::{AffineInputError, HelmertInputReason, OperationValidationContext};
pub use error::{ArgumentInputError, ArgumentInputReason};
pub use error::{
    BindingConfigError, CarrierInputError, CarrierInputReason, CrsError, EllipsoidInputError,
    EllipsoidRequirement, GeoError, GeoFailureCause, GeoJsonShapeError, GeoJsonWriteError,
    GeometryDomainError, ImageEndpointReason, IndexBindingError, IndexConfigError,
    IndexSerializationError, JsonSyntaxError, MatrixInputError, PatternInputError,
    ReferenceRegistrationReason, RetainedGeoCause, RetainedGeoError, UnitFactorReason,
    UnsupportedRefusal, VocabularyError, VocabularyNamespace, WktError, WktOrdinateContext,
    WktReason,
};
pub use error::{DistanceEnclosureReason, MetricInputError};
pub use error::{GcjInputReason, MercatorRequirement, ProjectionInputError};
pub use error::{GridConfigurationReason, GridDomainSide, ModelInputError};
pub use error::{MetricUnitError, MetricUnitReason};
pub use error::{PreparationBaselineReason, PreparationReceiptConsumer, SourcePreparationError};
pub use error::{SourceContactCoordinates, SourceContactReason};
pub use error::{TransverseInputError, TransverseInputReason};
pub use error::{TravelOperation, UnitParameterOperation, UnitParameterRequirement};
pub use exact::{Int, Rat};
pub use geodesic::NativeEntryOperation;
pub use geodesic::{PreparedGeodesic, PreparedGeodesicCache};
pub use geographic::LonLat;
pub use geom::{
    Coord, CoordDim, CoordSeq, Crs, Geometry, GeometryBody, GeometryKind, GeometryLiteral,
    GeometryShapeError, GeometryShapeReason, Rings,
};
pub use json::JsonValue;
pub use metric::{Metres, MetricEstimate, MetricProofReceipt, SquareMetres, XsdDoubleMetres};
pub use operation::{
    CoordinateOperation, OperationChain, OperationImagePoint, OperationPoint, TransformOutputGrid,
    TransformResult,
};
pub use prepared::{
    AzimuthLengthArc, OrientedInterior, PreparedCoordinate, PreparedCurve, PreparedEdge,
    PreparedEdgeKind, PreparedGeometry, PreparedPolygon, PreparedRegion, PreparedRegionKind,
    RegionInterior, ShortestGeodesicArc, SourceLinearEdge,
};
pub use profile::{
    AxisOrder, ExecutionLimits, ExecutionPolicy, ExecutionPolicyId, GeoBindingId,
    GeographicReference, ImplementationReceipt, PointLaw, PreparedEllipsoid, SemanticLawId,
};
pub use relations::{RelationFamily, SpatialRelation, transpose};
pub use topology::{
    SegmentIntersection, curve_boundary_points, has_area, intersect, locate, midpoint, on_segment,
    orientation, relate, relate_pattern, topological_dimension,
};
pub use vocab::{CrsUnit, DEFAULT_COORDINATE_SCALE, GeoTerm, GeoVocab, GeoVocabBuilder};
