// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use thin_rust_error::{ErrorValue, StructuredError};

use super::{
    FramingDamage, ParityRecovery, ReadError, ReadFailure, RecoveryRefusal, Resynchronization,
    SourceReadFailure,
};
use crate::v2::{
    DefinitionFindings, Generation, ItemKind, PayloadDamage, PayloadRefusal, ReferenceFindings,
    RowFindings, UnknownFrameType,
};

impl StructuredError for ReadError {
    thin_rust_error::error_visit! {
        @record self { offset, failure } => "gts-v2-read-error" {
            "offset" => ByteCount(self.offset as u128),
            "failure" => Cause(&self.failure),
        }
    }
}

impl StructuredError for ReadFailure {
    thin_rust_error::error_visit! {
        Empty => "gts-v2-read-empty" {},
        Generation(generation) => "gts-v2-read-generation" { "generation" => Record(generation) },
        Framing(cause) => "gts-v2-read-framing" { "cause" => Cause(cause) },
        DetectionBytes { required, limit, cause } => "gts-read-detection-bytes" {
            "required" => ByteCount(*required as u128), "limit" => ByteCount(*limit as u128),
            "cause" => Value(cause.as_ref().map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause))),
        },
        DetectionWork { required, limit, cause } => "gts-read-detection-work" {
            "required" => Unsigned(*required as u128), "limit" => Unsigned(*limit as u128),
            "cause" => Value(cause.as_ref().map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause))),
        },
        DetectionDepth { required, limit, cause } => "gts-read-detection-depth" {
            "required" => Unsigned(*required as u128), "limit" => Unsigned(*limit as u128), "cause" => Cause(cause),
        },
        ItemDepth { required, limit, cause } => "gts-v2-read-item-depth" {
            "required" => Unsigned(*required as u128), "limit" => Unsigned(*limit as u128), "cause" => Cause(cause),
        },
        FirstGenerationInput { required, available } => "gts-read-first-generation-input" {
            "required" => ByteCount(*required as u128), "available" => ByteCount(*available as u128),
        },
        FirstGenerationCapacity(cause) => "gts-read-first-generation-capacity" { "cause" => Cause(cause) },
        ItemCapacity{limit,boundary,length} => "gts-v2-read-item-capacity" {
            "limit"=>Unsigned(u128::from(*limit)), "boundary"=>ByteCount(*boundary as u128), "length"=>ByteCount(*length as u128),
        },
        NestingBound{limit,boundary,length} => "gts-v2-read-nesting-bound" {
            "limit"=>Unsigned(u128::from(*limit)), "boundary"=>ByteCount(*boundary as u128), "length"=>ByteCount(*length as u128),
        },
        SourceRead(failure) => "gts-v2-source-read-failed" { "extent" => Record(failure) },
        InvalidSourceReadExtent { failure, prefix_length } => "gts-v2-invalid-source-read-extent" {
            "extent" => Record(failure), "prefix_length" => ByteCount(*prefix_length as u128),
        },
        Classification(reason) => "gts-v2-read-classification" { "reason" => Code(reason.code()) },
        Wire(cause) => "gts-v2-read-wire" { "cause" => Cause(cause) },
        Registry(version) => "gts-v2-read-registry" { "version" => Unsigned(u128::from(*version)) },
        UncheckedBundle => "gts-v2-read-unchecked-bundle" {},
        NestedCapacity(digest) => "gts-v2-read-nested-capacity" { "digest" => Bytes(digest) },
        NestedDepth(digest) => "gts-v2-read-nested-depth" { "digest" => Bytes(digest) },
        NestedFile(digest) => "gts-v2-read-nested-file" { "digest" => Bytes(digest) },
        NestedWire { digest, cause } => "gts-v2-read-nested-wire" {
            "digest" => Bytes(digest), "cause" => Cause(cause),
        },
        NestedRegistry { digest, version } => "gts-v2-read-nested-registry" {
            "digest" => Bytes(digest),
            "version" => Value(version.map_or(ErrorValue::Absent, |v| ErrorValue::Unsigned(u128::from(v)))),
        },
        UnavailableHash(algorithm) => "gts-v2-read-unavailable-hash" { "algorithm" => Unsigned(u128::from(algorithm.get())) },
        Lineage => "gts-v2-read-lineage" {},
        Item(kind) => "gts-v2-read-item" { "kind" => Record(kind) },
        Frame(kind) => "gts-v2-read-frame" { "type" => Unsigned(u128::from(*kind as u8)) },
        UnknownFrame(kind) => "gts-v2-read-unknown-frame" { "kind" => Record(kind) },
        BrokenLink => "gts-v2-read-broken-link" {},
        PayloadDamage(cause) => "gts-v2-read-payload-damage" { "cause" => Cause(cause) },
        PayloadRefusal(cause) => "gts-v2-read-payload-refusal" { "cause" => Cause(cause) },
        Segment(cause) => "gts-v2-read-segment" { "cause" => Cause(cause) },
        ParityRepair(cause) => "gts-v2-read-parity-repair" { "cause" => Cause(cause) },
        Commit => "gts-v2-read-invalid-commit" {},
        Content(cause) => "gts-v2-read-content" { "cause" => Cause(cause) },
        MissingContent => "gts-v2-read-missing-content" {},
        InvalidValueRange => "gts-v2-read-invalid-value-range" {},
        SegmentOwnFold(segment) => "gts-v2-read-segment-own-fold" {
            "segment" => Unsigned(u128::from(*segment)),
        },
        Labelling(cause) => "gts-v2-read-labelling" { "cause" => Cause(cause.as_ref()) },
        Stopped(stop) => "gts-v2-read-work-stopped" { "stop" => Cause(stop) },
        BundleReport(cause) => "gts-v2-read-bundle-report" { "cause" => Cause(cause) },
        BundleCharge { field, allowance, charged } => "gts-v2-read-bundle-charge" {
            "field" => Code(field),
            "allowance" => Unsigned(u128::from(*allowance)),
            "charged" => Unsigned(u128::from(*charged)),
        },
        BundleBlobRange => "gts-v2-read-bundle-blob-range" {},
        Definitions(findings) => "gts-v2-read-definitions" { "findings" => Record(findings) },
        Rows(findings) => "gts-v2-read-rows" { "findings" => Record(findings) },
        References(findings) => "gts-v2-read-references" { "findings" => Record(findings) },
        AnnotationWidth => "gts-v2-read-annotation-width" {},
        BlobDigest => "gts-v2-read-blob-digest" {},
        MissingUnit(name) => "gts-v2-read-missing-unit" { "unit" => Record(name) },
        UnitLength(name) => "gts-v2-read-unit-length" { "unit" => Record(name) },
        RebuildCapacity(name) => "gts-v2-read-rebuild-capacity" { "name" => Record(name) },
        Fold(cause) => "gts-v2-read-fold" { "cause" => Cause(cause) },
        SegmentKeyUnavailable => "gts-v2-read-missing-key" {},
        FailedOpenings => "gts-v2-read-failed-openings" {},
        Seal(cause) => "gts-v2-read-seal" { "cause" => Cause(cause) },
        Signature(cause) => "gts-v2-read-signature" { "cause" => Cause(cause) },
        RecoveredResync(recovery) => "gts-v2-read-recovered-resync" { "recovery" => Record(recovery) },
        RecoveredParity(recovery) => "gts-v2-read-recovered-parity" { "recovery" => Record(recovery) },
        RecoveryRefused(refusal) => "gts-v2-read-recovery-refused" { "refusal" => Record(refusal) },
        FramingTail { damage, cause } => "gts-v2-read-framing-tail" {
            "damage" => Record(damage),
            "cause" => Value(cause.as_ref().map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause))),
        },
        OmittedContent => "gts-v2-read-omitted-content" {},
        DirectOnly { offset, reason } => "gts-v2-read-direct-only" {
            "offset" => ByteCount(u128::from(*offset)),
            "reason" => Record(reason),
        },
        ForwardStopped => "gts-v2-read-forward-stopped" {},
        DictionarySelectionAllocation(cause) => "gts-v2-read-dictionary-selection-allocation" { "cause" => Cause(cause) },
        ForwardInputTooLong => "gts-v2-read-forward-input-too-long" {},
    }
}

impl StructuredError for SourceReadFailure {
    thin_rust_error::error_visit! {
        @record self { offset, length } => "gts-v2-source-read-failure" {
            "offset" => ByteCount(u128::from(self.offset)),
            "length" => ByteCount(u128::from(self.length)),
        }
    }
}

impl StructuredError for Generation {
    thin_rust_error::error_visit! {
        First => "first_generation" {},
        Second => "second_generation" {},
        Unsupported(code) => "unsupported_generation" { "code" => Unsigned(u128::from(*code)) },
        Unrecognized => "unrecognized_generation" {},
    }
}

impl StructuredError for ItemKind {
    thin_rust_error::error_visit! {
        Header => "header" {},
        Frame => "frame" {},
        Offsets => "offsets" {},
        Locator => "locator" {},
        SnapshotLocator => "snapshot-locator" {},
        Resync => "resync" {},
        Unknown(code) => "unknown_item" { "code" => Unsigned(u128::from(*code)) },
    }
}

impl StructuredError for UnknownFrameType {
    thin_rust_error::error_visit! {
        Noncritical(code) => "unknown_frame_type" { "code" => Unsigned(u128::from(*code)) },
        Critical(code) => "unsupported_critical" { "code" => Unsigned(u128::from(*code)) },
    }
}

impl StructuredError for PayloadDamage {
    thin_rust_error::error_visit! {
        Malformed => "gts-v2-payload-malformed" {},
        DecodeFailed(cause) => "gts-v2-payload-decode" { "cause" => Cause(cause) },
        TrailingCompressedBytes => "gts-v2-payload-trailing-bytes" {},
        DecodedLength => "gts-v2-payload-decoded-length" {},
        PayloadDigest => "gts-v2-payload-digest" {},
        ReferenceTarget => "gts-v2-payload-reference-target" {},
    }
}

impl StructuredError for PayloadRefusal {
    thin_rust_error::error_visit! {
        StoredSize(length) => "gts-v2-payload-stored-size" { "length" => ByteCount(u128::from(*length)) },
        DecodedSize(length) => "gts-v2-payload-decoded-size" { "length" => ByteCount(u128::from(*length)) },
        TotalDecoded(length) => "gts-v2-payload-total-decoded" { "length" => ByteCount(u128::from(*length)) },
        NestingDepth => "gts-v2-payload-nesting-depth" {},
        UnknownCodec(code) => "gts-v2-payload-unknown-codec" { "code" => Unsigned(u128::from(*code)) },
        UnknownStorage(code) => "gts-v2-payload-unknown-storage" { "code" => Unsigned(u128::from(*code)) },
        Inherited { position, unknown_codec } => "gts-v2-payload-reference-unchecked" {
            "position" => Unsigned(u128::from(*position)),
            "unknown_codec" => Boolean(*unknown_codec),
        },
    }
}

impl StructuredError for DefinitionFindings {
    thin_rust_error::error_visit! {
        @record self { ill_formed_term, forward_reference, position_constraint, missing_values, capacity_refused_value, declared_order_violated } =>
        "gts-v2-definition-findings" {
            "ill_formed_term" => Boolean(self.ill_formed_term),
            "forward_reference" => Boolean(self.forward_reference),
            "capacity_refused_value" => Boolean(self.capacity_refused_value),
            "position_constraint" => Boolean(self.position_constraint),
            "declared_order_violated" => Boolean(self.declared_order_violated),
            "missing_values" => List(self.missing_values.iter().map(|value| ErrorValue::Record(value))),
        }
    }
}

impl StructuredError for RowFindings {
    thin_rust_error::error_visit! {
        @record self { forward_reference, opaque_term, position_constraint } => "gts-v2-row-findings" {
            "forward_reference" => Boolean(self.forward_reference),
            "opaque_term" => Boolean(self.opaque_term),
            "position_constraint" => Boolean(self.position_constraint),
        }
    }
}

impl StructuredError for ReferenceFindings {
    thin_rust_error::error_visit! {
        @record self { at, forward_reference, opaque_term } => "gts-v2-reference-findings" {
            "segment" => Unsigned(u128::from(self.at.segment)),
            "offset" => ByteCount(self.at.offset as u128),
            "forward_reference" => Boolean(self.forward_reference),
            "opaque_term" => Boolean(self.opaque_term),
        }
    }
}

impl StructuredError for FramingDamage {
    thin_rust_error::error_visit! {
        TornTail { offset, length } => "gts-v2-torn-tail" {
            "offset" => ByteCount(*offset as u128), "length" => ByteCount(*length as u128),
        },
        Undelimitable { offset, length } => "gts-v2-undelimitable-input" {
            "offset" => ByteCount(*offset as u128), "length" => ByteCount(*length as u128),
        },
    }
}

impl StructuredError for Resynchronization {
    thin_rust_error::error_visit! {
        @record self { offset, damage } => "gts-v2-resynchronization" {
            "offset" => ByteCount(self.offset as u128),
            "damage" => Value(self.damage.as_ref().map_or(ErrorValue::Absent, |damage| ErrorValue::Record(damage))),
        }
    }
}

impl StructuredError for ParityRecovery {
    thin_rust_error::error_visit! {
        @record self { damage, offset, detached } => "gts-v2-parity-recovery" {
            "damage" => Record(&self.damage),
            "offset" => ByteCount(self.offset as u128),
            "detached" => Boolean(self.detached),
        }
    }
}

impl StructuredError for RecoveryRefusal {
    thin_rust_error::error_visit! {
        @record self { segment, position, offset, length, requested_total } => "gts-v2-recovery-refusal" {
            "segment" => Unsigned(u128::from(self.segment)),
            "position" => Unsigned(self.position as u128),
            "offset" => ByteCount(self.offset as u128),
            "length" => ByteCount(self.length as u128),
            "requested_total" => ByteCount(u128::from(self.requested_total)),
        }
    }
}
