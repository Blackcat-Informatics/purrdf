// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The corpus as a PURREMB artifact whose target identifiers are the `train` row indexes.
//!
//! PURREMB numbers a target set's rows by ascending target identifier, so the artifact's row
//! order is a permutation of the producer's. Every path in the lane searches in artifact row
//! order and names its answers through identifiers read back out of the reopened artifact.

use purrdf::{
    AppliedStage, ArtifactIdentity, ArtifactIdentityKind, CanonicalMetadataInput,
    CertifiedEmbeddingSource, ContentDigest, DimensionalityPolicy, DistanceMetric, EffectivePrefix,
    EmbeddingBuilder, EmbeddingFamilyContract, EmbeddingTarget, EmbeddingView, ExtensionTarget,
    MatrixInput, MatrixRow, PrefixPostprocessing, ProjectionSpec, RdfDatasetBuilder,
    StageImplementation, TargetSet, TargetSetId, VectorDtype, VectorSpaceId, canonical_tlv,
    verify_embedding,
};
use purrdf_core::distance::{Arithmetic, Exact};

use super::acquire::Dataset;
use super::error::{LaneError, LaneResult, with_capacity};
use super::space::Space;

const BASE: &str = "https://example.org/bench/glove-25-angular/";
const ROW_KIND: &str = "https://example.org/bench/glove-25-angular/train-row";
/// The extension payload field that carries the row index.
const PAYLOAD_TAG: u16 = 3;

/// A written artifact and the writer's own row order.
pub struct Built {
    /// The canonical artifact bytes.
    pub bytes: Vec<u8>,
    /// Artifact row to `train` row index, as the writer ordered the targets.
    pub order: Vec<u32>,
    target_set: TargetSetId,
    full: VectorSpaceId,
    prefix: VectorSpaceId,
}

impl Built {
    /// The same artifact with its bytes replaced by a copy read back from storage.
    #[must_use]
    pub fn with_bytes(self, bytes: Vec<u8>) -> Self {
        Self { bytes, ..self }
    }
}

/// What reading the artifact back produced.
pub struct Reopened {
    /// The full-dimension rows in artifact order.
    pub full: Space,
    /// The leading-prefix rows in artifact order.
    pub prefix: Space,
    /// Artifact row to `train` row index, decoded from the identifiers the artifact retains.
    pub order: Vec<u32>,
}

fn engine<E: std::error::Error + Send + Sync + 'static>(
    context: &'static str,
) -> impl FnOnce(E) -> LaneError {
    move |error| LaneError::engine(context, error)
}

fn artifact_identity(
    name: &str,
    digest: ContentDigest,
    revision: Option<Vec<u8>>,
) -> LaneResult<ArtifactIdentity> {
    ArtifactIdentity::new(
        format!("{BASE}{name}"),
        "application/octet-stream",
        digest,
        revision,
        ArtifactIdentityKind::Single,
    )
    .map_err(engine("declaring an artifact identity"))
}

fn stage(name: &str) -> LaneResult<AppliedStage> {
    StageImplementation::new(
        format!("{BASE}{name}"),
        ContentDigest::of(name.as_bytes()),
        "application/octet-stream",
        vec![1],
    )
    .map(AppliedStage::Applied)
    .map_err(engine("declaring a stage"))
}

fn contract(
    file_sha256: &str,
    producer_revision: &str,
    dims: u32,
    prefix: u32,
) -> LaneResult<EmbeddingFamilyContract> {
    let model_digest = ContentDigest::from_hex(file_sha256)
        .ok_or_else(|| LaneError::shape("the whole-file digest", "is not base16 SHA-256"))?;
    Ok(EmbeddingFamilyContract {
        model: artifact_identity(
            "model",
            model_digest,
            Some(producer_revision.as_bytes().to_vec()),
        )?,
        engine: artifact_identity("engine", ContentDigest::of(b"engine"), None)?,
        tokenizer: artifact_identity("tokenizer", ContentDigest::of(b"tokenizer"), None)?,
        execution: stage("execution")?,
        subject_projection: stage("extension-subject-projection")?,
        preprocessing: AppliedStage::NotApplied,
        chunking: AppliedStage::NotApplied,
        pooling: stage("pooling")?,
        normalization: AppliedStage::NotApplied,
        truncation: AppliedStage::NotApplied,
        dtype: VectorDtype::F32,
        metric: DistanceMetric::Cosine,
        dimensionality: DimensionalityPolicy::matryoshka(vec![
            EffectivePrefix {
                dimension: prefix,
                postprocessing: PrefixPostprocessing::None,
            },
            EffectivePrefix {
                dimension: dims,
                postprocessing: PrefixPostprocessing::None,
            },
        ])
        .map_err(engine("declaring the prefix policy"))?,
        extensions: Vec::new(),
    })
}

fn row_target(index: u32) -> LaneResult<EmbeddingTarget> {
    ExtensionTarget {
        kind_identifier: ROW_KIND.into(),
        payload_encoding: "application/octet-stream".into(),
        payload: u64::from(index).to_le_bytes().to_vec(),
    }
    .into_target(true)
    .map_err(engine("minting a row target"))
}

/// Write the `train` rows to a PURREMB artifact, identifiers equal to the row index.
///
/// # Errors
///
/// [`LaneError::Engine`] when PURREMB refuses any declaration or the matrix.
pub fn build(
    dataset: &Dataset,
    file_sha256: &str,
    producer_revision: &str,
    prefix_dims: u32,
) -> LaneResult<Built> {
    let dims = u32::try_from(dataset.dims).map_err(|_| LaneError::shape("dims", "exceed u32"))?;
    let contract = contract(file_sha256, producer_revision, dims, prefix_dims)?;
    let family = contract.derive().map_err(engine("deriving the family"))?;
    let dataset_empty = RdfDatasetBuilder::new()
        .freeze()
        .map_err(engine("freezing the empty source"))?;
    let (source, _) = CertifiedEmbeddingSource::from_dataset(
        &dataset_empty,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .map_err(engine("certifying the empty source"))?;
    let dataset_target = source
        .dataset_target(true)
        .map_err(engine("minting the source target"))?;

    let mut rows = Vec::with_capacity(dataset.train_rows);
    for index in 0..dataset.train_rows {
        let index =
            u32::try_from(index).map_err(|_| LaneError::shape("train rows", "exceed u32"))?;
        rows.push((row_target(index)?, index));
    }
    rows.sort_unstable_by_key(|entry| entry.0.id);
    let order: Vec<u32> = rows.iter().map(|(_, index)| *index).collect();
    let target_set = TargetSet::new(rows.iter().map(|(target, _)| target.id).collect())
        .map_err(engine("building the target set"))?;
    let matrix_rows: Vec<MatrixRow<f32>> = rows
        .iter()
        .map(|(target, index)| {
            let start = *index as usize * dataset.dims;
            MatrixRow::new(
                target.id,
                dataset.train[start..start + dataset.dims].to_vec(),
            )
        })
        .collect();
    let mut targets = Vec::with_capacity(rows.len() + 1);
    targets.push(dataset_target);
    targets.extend(rows.into_iter().map(|(target, _)| target));
    let matrix = MatrixInput {
        family_id: family.id,
        target_set_id: target_set.id,
        stored_dimension: dims,
        rows: matrix_rows,
        projections: family
            .spaces
            .iter()
            .map(|space| {
                ProjectionSpec::derive(space.family_id, space.dimension, space.postprocessing)
            })
            .collect(),
    };
    let metadata = CanonicalMetadataInput {
        source,
        family_contracts: vec![contract],
        targets,
        target_sets: vec![target_set.clone()],
        relations: Vec::new(),
        token_spans: Vec::new(),
        external_bindings: Vec::new(),
        indexes: Vec::new(),
        extensions: Vec::new(),
    };
    let mut builder = EmbeddingBuilder::from_typed_metadata(metadata);
    builder.add_f32_matrix(matrix);
    let bytes = builder
        .build()
        .map_err(engine("encoding the artifact"))?
        .bytes;
    let [prefix_space, full_space] = family.spaces.as_slice() else {
        return Err(LaneError::shape(
            "the family",
            "does not declare two spaces",
        ));
    };
    Ok(Built {
        bytes,
        order,
        target_set: target_set.id,
        full: full_space.id,
        prefix: prefix_space.id,
    })
}

/// Reopen the artifact, verify it, and read both spaces and every row identifier back.
///
/// # Errors
///
/// [`LaneError::Engine`] when the artifact does not verify, and
/// [`LaneError::Verification`] when an identifier does not decode, is repeated, differs from
/// the writer's order, or names a row whose stored coordinates differ from `train`.
pub fn reopen(built: &Built, dataset: &Dataset) -> LaneResult<Reopened> {
    let exact = Exact::resolve().map_err(engine("resolving the exact arithmetic"))?;
    let mut view =
        EmbeddingView::from_bytes(&built.bytes).map_err(engine("opening the artifact"))?;
    verify_embedding(&mut view).map_err(engine("verifying the artifact"))?;
    let set = view
        .target_set(built.target_set)
        .ok_or_else(|| LaneError::verification("artifact", "the target set is absent"))?;
    let space = |id: VectorSpaceId| {
        view.effective_matrix(built.target_set, id)
            .map_err(engine("reading an effective matrix"))?
            .ok_or_else(|| LaneError::verification("artifact", "an effective matrix is absent"))
    };
    let full = space(built.full)?;
    let prefix = space(built.prefix)?;
    let rows = built.order.len();
    let mut order = with_capacity(rows, "the reopened row order")?;
    let mut seen = with_capacity(rows, "the reopened row marks")?;
    seen.resize(rows, false);
    let mut full_data = with_capacity(
        rows.checked_mul(dataset.dims)
            .ok_or_else(|| LaneError::shape("the corpus", "rows times dimensions overflow"))?,
        "the reopened full-width coordinates",
    )?;
    let mut prefix_data = Vec::new();
    for (row, written) in built.order.iter().copied().enumerate() {
        let id = set.target(row).ok_or_else(|| {
            LaneError::verification("identifier round trip", format!("row {row} has no target"))
        })?;
        let identity = view
            .target(id)
            .and_then(purrdf::TargetView::identity_bytes)
            .ok_or_else(|| {
                LaneError::verification(
                    "identifier round trip",
                    format!("row {row} retains no identity"),
                )
            })?;
        let payload = canonical_tlv(identity)
            .map_err(engine("reading a retained identity"))?
            .find(|entry| entry.tag == PAYLOAD_TAG)
            .and_then(|entry| entry.value.first_chunk::<8>().copied())
            .ok_or_else(|| {
                LaneError::verification(
                    "identifier round trip",
                    format!("row {row} carries no row index"),
                )
            })?;
        let index = u32::try_from(u64::from_le_bytes(payload))
            .ok()
            .filter(|index| (*index as usize) < rows)
            .ok_or_else(|| {
                LaneError::verification(
                    "identifier round trip",
                    format!("row {row} names an index outside train"),
                )
            })?;
        if std::mem::replace(&mut seen[index as usize], true) || written != index {
            return Err(LaneError::verification(
                "identifier round trip",
                format!("row {row} names train row {index}, which the writer did not place there"),
            ));
        }
        let stored = full.native_f32_row(row as u64).ok_or_else(|| {
            LaneError::verification("artifact", "a verified row has no native view")
        })?;
        let start = index as usize * dataset.dims;
        let original = &dataset.train[start..start + dataset.dims];
        if stored.len() != original.len()
            || stored
                .iter()
                .zip(original)
                .any(|(a, b)| a.to_bits() != b.to_bits())
        {
            return Err(LaneError::verification(
                "identifier round trip",
                format!("artifact row {row} does not hold the coordinates of train row {index}"),
            ));
        }
        full_data.extend_from_slice(stored);
        let head = prefix.native_f32_row(row as u64).ok_or_else(|| {
            LaneError::verification("artifact", "a verified prefix row has no native view")
        })?;
        if row == 0 {
            prefix_data = with_capacity(
                rows.checked_mul(head.len()).ok_or_else(|| {
                    LaneError::shape("the corpus", "rows times prefix width overflow")
                })?,
                "the reopened prefix coordinates",
            )?;
        }
        prefix_data.extend_from_slice(head);
        order.push(index);
    }
    let prefix_dims = prefix_data.len() / rows;
    Ok(Reopened {
        full: Space::new(rows, dataset.dims, full_data, exact)?,
        prefix: Space::new(rows, prefix_dims, prefix_data, exact)?,
        order,
    })
}
