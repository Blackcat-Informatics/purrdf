// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §9.3 identifies a committed transaction independently of its image.

use super::{
    Digest, Error, Export, Failure, Frozen, Head, Meter, Mode, Protection, Publication, Release,
    Request, RequestId, Resource, Storage, ValueName,
    definition::{pin, write_pin},
    protection::Plain,
};
use crate::cose::composite::SigningKey;
use crate::v2::{
    CompositeSigning, FrameField, FrameType, Item, LinkState, PayloadOutcome, RdfGraph, ReadGraph,
    ReadLimits, SegmentWriter, SignatureInputs, SignatureStatus, WholeFileRead,
    fields::{Fields, write_uint},
    read::blob::UnitDeclaration,
    read_second_only_with_file_outcome,
    signature::{COMPOSITE, key_identifier},
    working::label,
    writer::Buffer,
};
use purrdf_lex::cbor::head;

const RECORD_TAG: &str = "gts2 decision receipt";
const MAXIMUM: u64 = 1024;

/// Independent grant for one purpose and publication context. Both
/// validity endpoints are inclusive Unix seconds. Key trust is separate.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptGrant<'a> {
    /// P6 composite key identifier.
    pub signer: Digest,
    /// Authorized use, compared byte for byte.
    pub purpose: &'a str,
    /// Recipient of the original request.
    pub audience: Digest,
    /// Authorized release commit.
    pub release: Digest,
    /// Authorized state instance.
    pub instance: Digest,
    /// Authorized epoch.
    pub epoch: u64,
    /// First permitted evaluation time.
    pub from: i64,
    /// Last permitted evaluation time.
    pub through: i64,
    /// Permit decision association by this signer without an independent record.
    pub rely_on_signer: bool,
}

struct Record<'a> {
    head: Head,
    length: u64,
    purpose: &'a str,
    audience: Digest,
    signer: Digest,
}

impl<'a> Record<'a> {
    fn decode(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 > MAXIMUM {
            return Err(Error::Invalid);
        }
        let mut fields = Fields::new(bytes);
        fields.record(15)?;
        if fields.text()? != RECORD_TAG {
            return Err(Error::Invalid);
        }
        if fields.uint()? != 1 {
            return Err(Error::Unsupported);
        }
        let release = *fields.fixed_bytes()?;
        let definition = pin(&mut fields)?;
        let instance = *fields.fixed_bytes()?;
        let epoch = fields.uint()?;
        let generation = fields.uint()?;
        let request = RequestId {
            invocation: *fields.fixed_bytes()?,
            digest: *fields.fixed_bytes()?,
        };
        if generation == 0 || request.invocation == [0; 32] {
            return Err(Error::Invalid);
        }
        let identifier = *fields.fixed_bytes()?;
        let image = pin(&mut fields)?;
        let manifest = pin(&mut fields)?;
        let purpose = label(&mut fields)?;
        let audience = *fields.fixed_bytes()?;
        let signer = *fields.fixed_bytes()?;
        fields.finish()?;
        Ok(Self {
            head: Head {
                release,
                definition,
                instance,
                epoch,
                generation,
                identifier,
                image: image.digest,
                manifest,
                request,
            },
            length: image.length,
            purpose,
            audience,
            signer,
        })
    }

    fn encode(&self, meter: &mut Meter) -> Result<Plain, Error> {
        if self.purpose.is_empty() || self.purpose.len() > crate::v2::working::LABEL_LIMIT {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Work, MAXIMUM)?;
        let mut bytes = Buffer::default();
        let h = &self.head;
        head::write_head(&mut bytes, head::ARRAY, 15)?;
        head::write_text(&mut bytes, RECORD_TAG)?;
        write_uint(&mut bytes, 1)?;
        head::write_bytes(&mut bytes, &h.release)?;
        write_pin(&mut bytes, h.definition)?;
        head::write_bytes(&mut bytes, &h.instance)?;
        write_uint(&mut bytes, h.epoch)?;
        write_uint(&mut bytes, h.generation)?;
        head::write_bytes(&mut bytes, &h.request.invocation)?;
        head::write_bytes(&mut bytes, &h.request.digest)?;
        head::write_bytes(&mut bytes, &h.identifier)?;
        write_pin(
            &mut bytes,
            ValueName {
                digest: h.image,
                length: self.length,
            },
        )?;
        write_pin(&mut bytes, h.manifest)?;
        head::write_text(&mut bytes, self.purpose)?;
        head::write_bytes(&mut bytes, &self.audience)?;
        head::write_bytes(&mut bytes, &self.signer)?;
        if bytes.len() as u64 > MAXIMUM {
            return Err(Error::Invalid);
        }
        Ok(Plain(bytes.into_inner()))
    }

    fn authorized(&self, grant: &ReceiptGrant<'_>, time: i64) -> bool {
        grant.signer == self.signer
            && grant.audience == self.audience
            && grant.purpose == self.purpose
            && grant.release == self.head.release
            && grant.instance == self.head.instance
            && grant.epoch == self.head.epoch
            && (grant.from..=grant.through).contains(&time)
    }
}

/// The manifest witness may lack a decision. A matching manifest alone
/// cannot distinguish requests with the same image.
#[derive(Clone, Copy, Debug)]
pub struct Current {
    /// Externally witnessed instance.
    pub instance: Digest,
    /// Witnessed epoch.
    pub epoch: u64,
    /// Witnessed generation.
    pub generation: u64,
    /// Witnessed frozen manifest.
    pub manifest: ValueName,
    /// Decision independently witnessed at these same coordinates.
    pub decision: Option<Digest>,
}

/// Currency of this transaction relative to a separate witness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// Manifest and decision agree at the witnessed coordinates.
    Current,
    /// The witness is later.
    Stale,
    /// Evidence is absent or the witness precedes this publication.
    Unknown,
    /// Identity conflict or disagreement at equal coordinates.
    Invalid,
}

impl Current {
    fn compare(&self, head: &Head) -> Freshness {
        use std::cmp::Ordering;
        if self.instance != head.instance {
            return Freshness::Invalid;
        }
        match (head.epoch, head.generation).cmp(&(self.epoch, self.generation)) {
            Ordering::Less => Freshness::Stale,
            Ordering::Greater => Freshness::Unknown,
            Ordering::Equal if self.manifest != head.manifest => Freshness::Invalid,
            Ordering::Equal => match self.decision {
                None => Freshness::Unknown,
                Some(id) if head.identifier == id => Freshness::Current,
                Some(_) => Freshness::Invalid,
            },
        }
    }
}

/// Independent findings about one decision receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiptReport {
    /// Direct signature on a linked, committed blob.
    pub signature: Finding,
    /// P6 trust and time-bounded grant for this scope.
    pub authority: Finding,
    /// Original request association.
    pub request: Finding,
    /// Release, image and unsigned manifest.
    pub image: Finding,
    /// Independent publication evidence or explicit attester reliance.
    pub decision: Finding,
    /// Comparison with an independently witnessed current head.
    pub freshness: Freshness,
}

/// A single judgment. Never use receipt evidence to authorize retry or effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finding {
    /// The evidence was checked directly.
    Verified,
    /// A verified, authorized signer asserts the association.
    Attested,
    /// The proof or scope contradicts the requirement.
    Invalid,
    /// No independent trust or grant supports the assertion.
    Untrusted,
    /// The required verification key is unavailable.
    Unavailable,
    /// Independent evidence is missing.
    Incomplete,
    /// Another request or scope.
    Mismatch,
    /// The invocation identifies a different request.
    Conflict,
}

/// Independent inputs to receipt verification. Authenticate each witness
/// separately and supply the original immutable image and manifest.
#[derive(Clone, Copy)]
pub struct ReceiptCheck<'a> {
    /// P4 name and length of the exact receipt.
    pub receipt: ValueName,
    /// Exact authorized use.
    pub purpose: &'a str,
    /// Original invocation and actor, including the target audience.
    pub request: &'a Request<'a>,
    /// Original P4 image bytes.
    pub image: &'a [u8],
    /// Frozen manifest with graph and projection absent.
    pub manifest: &'a [u8],
    /// Time from the verifier's trusted clock, in Unix seconds.
    pub time: i64,
    /// Independent receipt grant for this purpose.
    pub grant: Option<ReceiptGrant<'a>>,
    /// Trusted publication evidence, distinct from the current witness.
    pub publication: Option<Head>,
    /// Current witness for freshness only.
    pub current: Option<Current>,
}
purrdf_hash::debug_non_exhaustive!(['a] ReceiptCheck<'a> {});

impl Release<'_> {
    /// Verify a directly signed, committed receipt and compare its image,
    /// request, decision and freshness independently. Unwrap confidential
    /// carriers in the authorized host before checking the original bytes.
    ///
    /// # Errors
    /// Return the typed read, admission or resource error for inaccessible
    /// content or an invalid receipt encoding. Individual judgments do not
    /// acknowledge a retry, validate an execution or prove effect delivery.
    pub fn verify_receipt(
        &self,
        carrier: &[u8],
        check: &ReceiptCheck<'_>,
        limits: ReadLimits,
        keys: &SignatureInputs<'_>,
        meter: &mut Meter,
    ) -> Result<ReceiptReport, Error> {
        if check.receipt.length > MAXIMUM {
            return Err(Error::Invalid);
        }
        let supplied = check.request.identity(meter)?;
        meter.debit(Resource::Input, carrier.len() as u64)?;
        let budget = super::meter::Verification::new(meter);
        let signatures = keys.metered(&budget);
        let result = read_second_only_with_file_outcome(carrier, limits, &signatures, None)
            .map_err(Error::from)
            .and_then(|whole| match whole {
                WholeFileRead::Opened(file) => Ok(file.graph),
                WholeFileRead::Unopened(file) => Err(super::unopened(file)),
            });
        budget.finish()?;
        let ReadGraph::Second(graph) = result? else {
            return Err(Error::Invalid);
        };
        let graph = graph.require_complete_content()?;
        if graph.references.visible.hides_blob(&check.receipt.digest) {
            return Err(Error::Opaque);
        }
        meter.debit(Resource::Work, graph.blobs.len() as u64)?;
        let blob = graph
            .blobs
            .iter()
            .find(|b| b.name == check.receipt)
            .ok_or(Error::Incomplete)?;
        meter.debit(Resource::Decoded, check.receipt.length)?;
        if meter.unit(&blob.bytes)? != check.receipt.digest {
            return Err(Error::Invalid);
        }
        let record = Record::decode(&blob.bytes)?;
        let (signature, trusted) =
            direct_signature(&graph, carrier, check.receipt, record.signer, meter)?;
        let scope = record.purpose == check.purpose && record.audience == check.request.audience;
        let authority = if !scope {
            Finding::Invalid
        } else if trusted
            && check
                .grant
                .as_ref()
                .is_some_and(|g| record.authorized(g, check.time))
        {
            Finding::Verified
        } else {
            Finding::Untrusted
        };
        let head = record.head;
        let request = if supplied.invocation != head.request.invocation {
            Finding::Mismatch
        } else if supplied != head.request {
            Finding::Conflict
        } else if check.request.expected.checked_add(1) != Some(head.generation)
            || check.request.release != head.release
            || check.request.definition != head.definition
            || check.request.audience != record.audience
        {
            Finding::Mismatch
        } else {
            Finding::Verified
        };
        let image = if record.length != check.image.len() as u64 {
            Finding::Invalid
        } else {
            match self.restore_export(&head, check.image, check.manifest, meter) {
                Ok(_) => Finding::Verified,
                Err(cause @ Error::Access(purrdf_model::layout::AccessError::Storage(_))) => {
                    return Err(cause);
                }
                Err(Error::Invalid | Error::Mismatch | Error::Access(_)) => Finding::Invalid,
                Err(cause) => return Err(cause),
            }
        };
        let decision = match check.publication {
            Some(actual) if actual == head => Finding::Verified,
            Some(_) => Finding::Invalid,
            None if authority == Finding::Verified
                && check.grant.is_some_and(|g| g.rely_on_signer) =>
            {
                Finding::Attested
            }
            None => Finding::Incomplete,
        };
        Ok(ReceiptReport {
            signature,
            authority,
            request,
            image,
            decision,
            freshness: check
                .current
                .map_or(Freshness::Unknown, |w| w.compare(&head)),
        })
    }
}

// Only the signature list at this exact blob frame counts. A later
// authenticated commit or another signed blob cannot supply it.
fn direct_signature(
    graph: &RdfGraph<'_>,
    carrier: &[u8],
    name: ValueName,
    signer: Digest,
    meter: &mut Meter,
) -> Result<(Finding, bool), Error> {
    use crate::v2::SignatureUnverified;
    meter.debit(Resource::Work, graph.frame_wire.len() as u64)?;
    meter.debit(Resource::Work, graph.signatures.len() as u64)?;
    meter.debit(Resource::Work, graph.segment_durability.len() as u64)?;
    let mut signatures = graph.signatures.iter().peekable();
    let mut segments = graph.segment_durability.iter().peekable();
    let mut finding = Finding::Invalid;
    for frame in &graph.frame_wire {
        if frame.frame_type != Some(FrameType::Blob as u64)
            || frame.payload != PayloadOutcome::Verified
            || frame.link == LinkState::Broken
            || frame.decoded_length != Some(name.length)
        {
            continue;
        }
        let item = carrier
            .get(frame.offset..)
            .and_then(|tail| tail.get(..frame.length))
            .ok_or(Error::Invalid)?;
        meter.debit(Resource::Work, item.len() as u64)?;
        let item = Item::first_with_depth(item, crate::v2::NESTING_LIMIT)
            .map_err(|_| Error::Invalid)?
            .ok_or(Error::Invalid)?;
        let envelope = item
            .frame()
            .map_err(|_| Error::Invalid)?
            .ok_or(Error::Invalid)?;
        let mut content = envelope.read_field(FrameField::Content);
        if UnitDeclaration::read(&mut content, true)?.digest != name.digest {
            continue;
        }
        while signatures.next_if(|s| s.offset < frame.offset).is_some() {}
        let Some(results) = signatures.next_if(|s| s.offset == frame.offset) else {
            continue;
        };
        while segments.next_if(|s| s.segment < frame.segment).is_some() {}
        let Some(segment) = segments.peek() else {
            continue;
        };
        if segment.segment != frame.segment
            || segment.committed_frames == 0
            || segment
                .uncommitted_tail
                .is_some_and(|tail| tail.position <= frame.position)
        {
            continue;
        }
        meter.debit(Resource::Work, results.checks.len() as u64)?;
        for check in &results.checks {
            if check.algorithm == COMPOSITE && check.key_id == signer {
                match check.status {
                    SignatureStatus::Valid => return Ok((Finding::Verified, check.authenticated)),
                    SignatureStatus::Unverified(SignatureUnverified::KeyNotHeld) => {
                        finding = Finding::Unavailable;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok((finding, false))
}

/// Authorized signer and storage boundary for one publication. Enforce
/// exclusion from the initial check through the final receipt check.
pub trait ReceiptStorage: Storage {
    /// Verify independent evidence of authorized publication and of
    /// storage history, including clear slots. Establish the exact
    /// witnessed decision for subsequent currency checks. Verify that
    /// the signer and use remain authorized at issuance.
    ///
    /// # Errors
    /// Deny missing history, uncertainty, lost exclusion or a stale grant.
    fn witness(&mut self, publication: &Head, grant: &ReceiptGrant<'_>) -> Result<(), Error>;

    /// Recheck the authority to sign and release the exact observation
    /// under the current fence, including revocation and expiry.
    ///
    /// # Errors
    /// Deny an unsupported or revoked signing grant.
    fn authorize_receipt(&self, publication: &Head, grant: &ReceiptGrant<'_>) -> Result<(), Error>;
}

/// Signing authority for one new request. Protect private results within
/// the same boundary as the working image and deliver the exact bytes
/// under the granted audience's independent P8 policy.
pub struct Issuer<'a> {
    /// Independent signing authorization.
    pub grant: ReceiptGrant<'a>,
    /// Trusted evaluation time in Unix seconds.
    pub time: i64,
    /// Signing key in host custody.
    pub key: &'a SigningKey,
    /// Host randomness policy for this signature.
    pub mode: CompositeSigning<'a>,
}
purrdf_hash::debug_non_exhaustive!(['a] Issuer<'a> {});

/// Immutable original evidence. Keep the carrier intact when exporting
/// or rewrapping it, including its opener and covering commit.
pub struct Receipt {
    /// Verified unsigned observation of this publication.
    pub frozen: Frozen,
    /// Exact receipt blob name.
    pub name: ValueName,
    carrier: Plain,
}
purrdf_hash::debug_non_exhaustive!(Receipt {});
impl Receipt {
    /// Complete signed carrier with no mutable slots.
    #[must_use]
    pub fn carrier(&self) -> &[u8] {
        &self.carrier.0
    }
}

/// A locally durable publication and the independent result of issuance.
/// An issuance failure cannot undo a publication. Never resubmit it to
/// obtain a receipt.
#[derive(Debug)]
pub struct AttestedPublication {
    /// Durable local decision, including an idempotent reply.
    pub publication: Publication,
    /// A retry has no new evidence. Preserve the cause when issuance fails.
    pub receipt: Result<Option<Receipt>, Failure>,
}

impl Release<'_> {
    /// Publish a new request, then issue evidence under the same exclusive
    /// fence. Resolution cannot request a receipt. A matching retry returns
    /// the prior publication without signing again.
    ///
    /// # Errors
    /// Reject an invalid grant before submission. Propagate publication
    /// failures and uncertainty. Check the separate receipt result for
    /// any subsequent fence, witness, reread, signing or resource failure.
    pub fn publish_attested(
        &self,
        host: &mut dyn ReceiptStorage,
        request: &Request<'_>,
        mut protection: Protection<'_, '_>,
        issuer: Issuer<'_>,
        meter: &mut Meter,
    ) -> Result<AttestedPublication, Failure> {
        let grant = issuer.grant;
        meter.hash(KEY_MESSAGE).map_err(Failure::Refused)?;
        let signer = key_identifier(COMPOSITE, &issuer.key.verifying_key().to_bytes());
        if signer != grant.signer
            || grant.release != self.admission.release
            || grant.instance != self.definition.instance
            || grant.epoch != self.definition.epoch
            || grant.audience != request.audience
            || grant.purpose.is_empty()
            || grant.purpose.len() > crate::v2::working::LABEL_LIMIT
            || !(grant.from..=grant.through).contains(&issuer.time)
        {
            return Err(Failure::Refused(Error::Denied));
        }
        let pin = host
            .check(super::Authority::Edit(request))
            .map_err(Failure::Refused)?;
        let publication = self.execute(
            host,
            request,
            Mode::Submit,
            &mut protection,
            meter,
            &mut super::Session::new(0),
        )?;
        let receipt = if publication.recovered {
            Ok(None)
        } else {
            let head = publication.head;
            let record = Record {
                head,
                length: self.definition.initial.length,
                purpose: grant.purpose,
                audience: request.audience,
                signer,
            };
            let issue = || -> Result<Receipt, Failure> {
                let export = Export {
                    actor: request.actor,
                    audience: request.audience,
                    expected: head,
                };
                let check = |host: &dyn ReceiptStorage| {
                    for authority in [
                        super::Authority::Edit(request),
                        super::Authority::Freeze(&export),
                    ] {
                        if host.check(authority)? != pin {
                            return Err(Error::Mismatch);
                        }
                    }
                    host.authorize_receipt(&head, &grant)
                };
                if host
                    .check(super::Authority::Edit(request))
                    .map_err(Failure::Refused)?
                    != pin
                {
                    return Err(Failure::Refused(Error::Mismatch));
                }
                host.witness(&head, &grant).map_err(Failure::Refused)?;
                check(host).map_err(Failure::Refused)?;
                let frozen = self.freeze(host, &export, protection.key(), meter)?;
                check(host).map_err(Failure::Refused)?;
                let body = record.encode(meter).map_err(Failure::Refused)?;
                let expected =
                    price_carrier(body.0.len() as u64, meter).map_err(Failure::Refused)?;
                let mut writer = SegmentWriter::new(Buffer::default())
                    .map_err(Error::Storage)
                    .map_err(Failure::Refused)?;
                let name = writer
                    .attest_blob(&body.0, issuer.key, issuer.mode)
                    .map_err(Error::from)
                    .map_err(Failure::Refused)?;
                writer
                    .add_commit()
                    .map_err(Error::from)
                    .map_err(Failure::Refused)?;
                let carrier = Plain(writer.into_inner().into_inner());
                if carrier.0.len() as u64 != expected {
                    return Err(Failure::Refused(Error::Invalid));
                }
                check(host).map_err(Failure::Refused)?;
                host.current(&head).map_err(Failure::Refused)?;
                Ok(Receipt {
                    frozen,
                    name,
                    carrier,
                })
            };
            issue().map(Some)
        };
        Ok(AttestedPublication {
            publication,
            receipt,
        })
    }
}
// Schedule for one uncompressed blob signed under P6 and its plain
// covering commit. Debit the complete, bounded output before staging it.
const KEY_MESSAGE: u64 = 5 + crate::cose::composite::PUBLIC_KEY_LENGTH as u64;

fn price_carrier(length: u64, meter: &mut Meter) -> Result<u64, Error> {
    use crate::cose::composite::{CONTEXT_LENGTH, REPRESENTATIVE_LENGTH, SIGNATURE_LENGTH};
    use crate::v2::snapshot::transport::HEADER;
    let width = head::head_len(length) as u64;
    // The plain frame holds the length twice. Its fixed part includes
    // the signature record, its key id and the signature string head.
    let blob = 152 + 2 * width + length + SIGNATURE_LENGTH as u64;
    let output = HEADER.len() as u64 + blob + 114;
    meter.debit(Resource::Work, output)?;
    meter.debit(Resource::Written, output)?;
    // Header, range leaf, P4 name, payload and P1 identity.
    for size in [HEADER.len() as u64, 35, length, length, 109 + width] {
        meter.hash(size)?;
    }
    // Both signing and self-verification calculate the key identifier,
    // subject and representative. The component order differs.
    let classical = REPRESENTATIVE_LENGTH as u64;
    let pq = classical + CONTEXT_LENGTH as u64;
    for (first, second) in [(pq, classical), (classical, pq)] {
        for size in [KEY_MESSAGE, 104, 32, first, second] {
            meter.hash(size)?;
        }
    }
    // Second range leaf and node, range root, empty commit payload,
    // commit identity and its range leaf.
    for size in [35, 69, 37, 0, 109, 35] {
        meter.hash(size)?;
    }
    Ok(output)
}
