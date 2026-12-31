# Working state

Use [P12](https://github.com/Blackcat-Informatics/gmeow-gts/blob/29c675e609974d388795432fccfe5a1f46032e79/docs/v2/P12.md)
to interpret a working file. The public Rust operations live in
`purrdf_gts::v2::state`. An ordinary GTS read inspects the carrier.
Selecting a generation, reading a field and publishing a change are
separate operations with distinct grants.

## Admit a release

Supply the exact immutable prefix, its independently trusted commit
identifier and the definition pin to `Release::admit`. Every segment
must use registry 3. The prefix cannot contain state pages. The release
must bind the definition, schema, layout, initial image and required
objects visibly. For a nonzero epoch also supply the preceding definition
and manifest pins. This check establishes the immediate references.
A host moving between epochs must separately verify the authorized
mapping, candidate identity, new key material and witness transition.

Keep any clear materialization of private release assets in protected
storage. A private working page protects its payload. The prefix, outer
pins, frame locations and access pattern remain visible. Distribute
confidential releases and observations under their own P8 protection.

## Deliver an intact release

Use `RecipientWriter::add_private_blob` for one complete immutable
release, including every opener, predecessor, signature and certificate.
Use a fresh key context, reserve the pack and member index separately
and sign the outer commit. Keep release metadata out of clear bindings,
indexes and hints.

Pass `Delivery::open` an independently trusted P4 pin of the original
bytes and an outer grant. The outer checkpoint must cover the exact
carrier approved for the audience, including the recipients, context
and public metadata. The reader checks the key identifier on the opened
pack and verifies the complete member. A clear copy or a recipe cannot
supply that evidence.

Supply a separate inner grant for the original release. Both grants
require a strict publisher policy and an exact checkpoint. Only the
inner admission authorizes the release. The callback runs inside the
protected host after both admissions. Keep any retained assets and the
materialized working file in protected storage. Repacking must preserve
the exact inner bytes. Rewriting them requires fresh evidence.

## Initialize and recover

Use `Release::initialize` to build a private candidate for installation.
It emits revision 2 slots in two banks and a terminal commit covering
the opener alone. The two decisions initially select bank zero.
Durably install the candidate under the host fence and pass the actual
reread to `Candidate::verify_installation` before publication. Verify
the independently held witness before serving the file.

For `Release::recover`, use a locked view or an immutable copy taken under
the lock. A successful selection checks both decisions locally and verifies
the winning directory and entire image. Damage to a selected page is fatal.
An unselected torn page need not prevent recovery. The returned `Head`
includes the decision identifier and the pin of the unsigned frozen manifest
with absent graph and projection. Match that pin as well as the instance,
epoch and generation against a separate trusted witness. For `Release::read`
authorize the requested value and its presence bit. A field grant does
not authorize disclosure of its whole page.

Use `representation_pin` over the entire byte snapshot for range delivery.
Retain that exact snapshot across requests. Damage to an inactive slot
changes this validator even if the selected generation remains unchanged.

## Verify one page or field

Use `Recovery::decision_pin` under a trusted full recovery or supply
an independent attestation of that result. Bind the immutable prefix
and exact representation to the release. Keep a shared lock or take
an immutable snapshot. A network adapter must enforce a strong
validator on each range and report the identity observed in its
response. Abort the operation on any change.

Implement `RangeSource::authorize` to require that binding, the
decision, the audience and the requested disclosure. Keep intermediate
directory bytes and equality information inside the verifier. Require
a separate proof grant to export them through `Recovery::prove_page`.
The proof includes adjacent identifiers. Restrict its handling even
when no opening key accompanies it.

Choose `Membership::Directory` to check selected identifiers at their
computed offsets, or pass a single compact proof for each required
coordinate. Never retry a contradiction with another method. Use
`PageGrant::read_page` for a whole logical page. Use
`PageGrant::read_field` to lend only the typed value to the recipient.
The latter also checks a distant presence bit under the same decision.
An absent element must contain zero value bits.

Membership proves no other page, whole image, durability or freshness.
Measure range requests in the adapter. Read the separate operation
meters for fetched bytes, proof bytes, decoded data and hash work.

### Host callbacks

Call `access_gts_state` in Python or `accessGtsState` in JavaScript
with the exact release prefix, independent pins, synchronous host,
operation and position. Pass the release read limits and ten operation
ceilings in `Charges` order. Use bytes and unsigned integers in Python,
and Uint8Array and BigInt in JavaScript. The returned `charges` include
prefix admission. Native refusals carry the charges accepted before
the refusal and retain the first host exception as `__cause__` or
`hostCause`.

Use the following fields for the trusted record. All digests and opaque
identifiers occupy 32 bytes.

| Scope | Fields |
| --- | --- |
| Release | `release`, `definition`, `definition_length`, `instance`, `epoch` |
| Nonzero epoch | `previous_definition`, `previous_definition_length`, `previous_manifest`, `previous_manifest_length` |
| Decision | `decision`, `bank`, `generation`, `image`, `manifest`, `manifest_length`, `invocation`, `request` |
| Host | `identity`, `length`, `validator`, `audience` |

For `page` or `proof`, the position is a zero-based coordinate. For
`field`, supply the field identifier and its zero-based `index`.
Omit `proof` for directory verification. Supply `presence` as a
second proof or the string `directory` exactly when the presence
bit occupies another page. Only `proof` returns directory evidence.
It requires full recovery and explicit permission to disclose the proof.

Keep the host inside the trusted verifier. Implement these methods.

- `authorize(decision, audience, identity, length, validator, kind, position, index)`
  checks the exact grant throughout the operation. For private
  verification require authority to handle the selection, neighbouring
  identifiers and equality information internally, even for a field read.
- `fetch(identity, length, validator, offset, count)` returns the observed
  `identity`, `length`, `validator` and exact `data` in one record. Return
  None or null for a missing range. Raise an exception on transport failure.
- For private slots, `key(name)` supplies the 32-byte assigned secret or
  None or null. Keep its source and lifetime under host protection.
  `remaining()` reports remaining failed opens. `opening()` durably
  reserves one attempt and returns its unsigned token. Zero is valid.
  Use None or null for an unknown count or unavailable reservation.
  Never return a boolean. `verified(token)` refunds that exact reservation.
  `report(remaining, lostBank)` notifies the custodian. Missing report
  fields use None or undefined. Both notifications must complete
  synchronously and return None or undefined.

## Publish and reconcile

The host implements `Storage`. It must exclude other writers, readers
and replacements across the complete operation. Enforce the fence on every
write, including delayed writes after revocation. Refuse an incapable
backend before mutation. Keep a stable identity and extent, protect the
certified prefix, and ensure interruption cannot alter adjacent bytes.
A timed lease or an advisory lock alone cannot supply these guarantees.

Pass a unique invocation and the original expected generation in a
`Request`. Use `Action::Changes` for direct edits. Order changes by field
and element without duplicates. Use `Action::Invoke` for a released operation.
`Release::transact` in `Mode::Submit` rechecks grants, flushes, rereads
the current selection and checks the witness. It validates a complete
candidate and reserves work for verification before writing. Each changed
page goes to the opposite bank at that coordinate. Flush and verify these
writes before replacing the opposite decision. An unchanged image still
requires a new decision. A successful local publication requires a second
flush and full recovery. The host must separately advance its witness and
track any dependent effects.

On `Failure::Indeterminate` keep the fence and the original request.
Use `Mode::Resolve` to flush and recover without writing any slot. Only
the same invocation, request digest and expected generation plus one
establish the original publication. Never rebase an uncertain request.
Resolution returns no guest output or effect authorization.

Use `Release::freeze` with a full image disclosure grant. It requires
the witnessed head before and after the barrier and independent reread.
Publish the immutable image before its manifest in a separate carrier.
Revision 1 slots permit recovery and freeze only. Mixed slot revisions
are invalid. The slot revision is independent of the segment registry.

## Invoke a released operation

Use `SegmentWriter::add_executable` to append the P1 descriptor record.
Bind the operation IRI to the returned frame identifier in the same
segment before the release commit. Bind the code and definition IRIs
to their respective blobs. The frame carries no executable bytes.

`Release::inspect_operation` resolves the selected P3 binding and checks
the descriptor, state definition and program availability without running
code. Bind the operation IRI, descriptor identifier, ordered inputs and
ordered observations in an `Invocation`. The request digest covers those
original bytes. A receipt verifier checks the same request without a VM.

Before granting guest access, upgrade every required receipt verifier,
including Python and JavaScript clients, to a build that decodes invocation
requests. Keep a compatible verifier, the original request and its evidence
available through rollback. A direct edit has a different request digest.
Retrying a committed invocation cannot replace its receipt.

`Storage::guest` denies invocation by default. Supply a separate grant
for the authenticated actor, audience, release, instance, epoch and
expected generation under the writer fence. Pin the program, policy,
runtime and budget. Permit only the named imports, read ranges, write
ranges, bit masks, disclosures and effects. A write grant alone gives
no read access. A bulk transfer checks every position and value before
the first update. A later read sees earlier staged writes.

The portable `guest::WASM` profile accepts Core 1 integer functions,
direct calls, structured control flow, locals, globals and one bounded
memory with active data segments. Export `memory` and an entry that
takes and returns an i32. Meter revision 2 validates every function
before instantiation. It charges the memory extent before allocation,
charges each dispatched instruction and limits the explicit call stack
and nested blocks to 1024 each. Only declared `gts` functions can be
imported. A start function, table or indirect call is unsupported.

The portable `guest::LUA` profile accepts a subset of UTF-8 Lua 5.4
source returning a table with one entry function. Meter revision 2
evaluates the top level before supplying the handle. Use lexical locals,
assignments, integer expressions, comparisons, `if`, `while`, `byte`,
`char` and declared `gts` calls. User-defined helper functions and
general table operations are unsupported. Neither adapter supplies
ambient host services.

Set finite compilation work and memory ceilings independently of the five
execution ceilings. Each execution ceiling is the smaller of the grant
and descriptor limits. Record the exact adapter build, features, meter,
grants and starting state for replay. Use `Meter::guest_charges` to
inspect accepted debits even on failure. Charge memory cumulatively,
including temporary buffers, and count each touched logical byte once.
Both adapters clear discarded stack slots. Growing the Wasm operand
stack or linear memory charges the entire replacement buffer before
copying and clearing the old storage.

Only a new durable publication returns `Publication::execution`.
Use `Results::record` for the prior state, actor, audience, policy,
program, runtime and charges. Its committed `head()` binds the resulting
image and exact request, including inputs and ordered observations.
Recovery and idempotent retry return no output or intents. After a lost
publication reply use `Mode::Resolve` with the original request. Recovery
checks reconciliation authority without requesting a runtime grant.

An interruption between publication and the first reservation can lose
an intent permanently. A recovered decision cannot supply its bytes or
authorize a send. Do not enable a workflow that requires guaranteed
delivery through this interface. If the work must survive that gap,
record the obligation in the committed application state and use a
separately authorized operation to process it. Never reconstruct a send
permit from an execution record, receipt or retry.

Use `Results::dispatch` with a separately authorized `guest::EffectHost`
for an external attempt. All hosts share a durable ledger keyed by
release, invocation and zero-based intent ordinal. Check the witness
and disclosure grant, bind the exact request, decision, label and bytes
to that key and reserve it atomically. Only the first reservation gives
a send permit. Keep the key pending on a lost response or failed
settlement. Call `EffectKey::reconcile` to check independent destination
evidence after discarding the execution result. A pending key never
permits another send. Neither a signed receipt nor a committed state
proves that a destination accepted an effect.

The host ledger keys committed intents as the [GTS v2 invocation ABI](https://github.com/Blackcat-Informatics/gmeow-gts/blob/29c675e609974d388795432fccfe5a1f46032e79/docs/v2/P12.md#6-invocation-abi) defines, and reserves each key before any send.

## Reuse verification under an exclusive fence

Use `Session::new(maximum_retained)` for repeated edits of one
protected object. Call `Session::transact` with the same inputs as
`Release::transact` and the admitted release. Keep the session inside
the private boundary of the recovered image. Discard it before releasing
the fence. Freeze, handoff and reconciliation require independent reads.

Implement `Storage::continuity` only when the host detects every change
to every byte, including corruption, rollback and writes through other
handles. Bind the fence to the object, writer, grants and key assignment.
Return an exact version on each check. Advance that version under the
same fence only for the admitted writes. Retire the fence on any
unexplained change. Keep the ordinary authority, key ledger, extent,
durability and witness checks in force.

Read `Session::traffic` after each attempt. `Full` covers ordinary reads,
unavailable protection, insufficient retention and retries.
`Establish` starts with full recovery and a full durable reread.
`Reuse` checks both decisions and verifies changed slots from storage.
Both protected methods retain the file mirror, selected image, page
generations and directory with separate bounded hash trees. The
directory includes selection bits and identifiers. Each tree holds
twice the number of 1024-byte chunks minus one node.

For a new submission, loss of continuity before writing discards the
retained evidence and restarts full verification under the remaining
budget. Once a matching request is recognized, recovery is the only
permitted operation. Loss of continuity during reconciliation or after
a write gives an indeterminate outcome. Keep the file fenced. The
traffic report counts actual range requests in bytes, hash inputs,
payload copies, writes submitted and storage retained. Measure any
work inside the storage adapter separately. The meter still charges
the full logical verification and additional work for the trees.

## Verify a decision receipt

Two requests can publish identical image and manifest bytes. Use
`Release::publish_attested` to bind a specific request to the decision
that published it. Keep the writer fence through the final authority
check. The host verifies publication history and witnesses the new head.
The engine rereads and freezes that head, signs the receipt blob directly
and writes a covering commit in a separate immutable carrier.

Check the publication result before the receipt result. A signing or
disclosure failure leaves the published edit in place. A retry supplies
no new receipt. Retain the complete original carrier, release, request,
image, manifest and independent evidence under the applicable retention
policy. Preserve the exact bytes across export or migration. Use private
delivery for confidential content and verify inside the authorized host.

Call `Release::verify_receipt` with the original objects. Compare each of
the six judgments independently. Verify the signature with the held
key. Authority also requires P6 trust and a matching grant.
A different invocation gives `mismatch`. Reusing the invocation
for another request gives `conflict`. Direct decision verification needs
the original publication record. A grant permitting reliance on the
signer alone can give `attested` when that record is absent.
A matching manifest without a witnessed decision gives `unknown`
freshness. A conflicting decision at that head gives `invalid`. An
older publication can remain verifiable and `stale`. Never use these
results to authorize a retry, execution, validation or effect delivery.

### Receipt inputs for Python and JavaScript

Pass the immutable prefix, complete carrier, canonical P1 request,
logical image and unsigned manifest in that order. Keep both optional
manifest fields absent. Supply a separate trusted record, requested
purpose, read limits, ten meter ceilings and P6 keys. Each file has
its own P7 budget. The five inputs share the P12 budget. Give each
identifier as 32 bytes and each time as signed Unix seconds. Use
integers in Python and BigInt in JavaScript. Use booleans for flags.

| Trusted inputs | Fields |
| --- | --- |
| Always | `release`, `definition`, `definition_length`, `epoch`, `receipt`, `receipt_length`, `time`, `grant`, `publication`, `current` |
| Nonzero epoch | `previous_definition`, `previous_definition_length`, `previous_manifest`, `previous_manifest_length` |
| Grant for this release and epoch | `signer`, `grant_purpose`, `audience`, `grant_instance`, `valid_from`, `valid_through`, `rely_on_signer` |
| Independent publication | `instance`, `generation`, `decision`, `image`, `manifest`, `manifest_length`, `invocation`, `request` |
| Current witness | `current_instance`, `current_epoch`, `current_generation`, `current_manifest`, `current_manifest_length`, `witnessed_decision` |
| Witnessed decision | `current_decision` |

The trusted `request` field holds a digest. Supply the request bytes
separately. The grant interval includes both endpoints. Supply the
granted purpose from an independent policy even when it matches the
requested purpose. The result carries `signature`, `authority`, `request`,
`image`, `decision`, `freshness` and `charges`.

## Preserve and check a frozen observation

Freeze the selected generation under the storage lock. Use
`observation::Subject::frozen` to retain its release, definition,
instance, epoch, generation and two P4 pins. Preserve the original
admission and trust inputs separately. An edit to the live file
cannot update a frozen value.

Call `Release::archive` to append the image and manifest to the
immutable release in a new registry 3 segment. Pass no attestations
for an unsigned observation. For each signed judgment the validator
supplies the outcome, field ranges, optional predicate, purpose,
audience, policy version, evidence and claimed time. Issue only
revision 2 statements. Each signer needs a separate grant for the
exact subject and scope, valid at the supplied trusted instant.
The signature covers its own blob. A commit covers the segment.
Refer to an admitted release asset by its existing pin. Supply later
assets in publication order. The image and manifest may use P4 packs
or recipes. Only an ordinary blob can carry the statement itself.

On another host, admit the same release and call
`Release::verify_observations` with the complete original bytes.
Supply the expected subject and request independently. For an
execution claim also supply the admitted invocation audience.
`Release::inspect_operation` checks the descriptor and its bindings
without loading code. A declaration can name an unavailable program
or an unknown runtime. Neither inspection nor a signed result
authorizes execution or dispatch.

Keep each judgment in file order. A signed failure can have a valid
signature. An unsigned image carries no outcome. A statement that
omits a signed purpose and audience under revision 1 has unsupported
scope and authority. Statement revisions do not select a registry.
Use `Report::accepts` with the required currency and timestamp policy
for the individual judgment. To read a historical field, apply that
policy inside `Release::inspect_observations` and grant the requested
element separately to `Image::read`.

Compare the manifest pin at the witnessed instance, epoch and
generation. A valid older image can be stale. Keep claimed time,
trusted verification time and the independently certified upper
bound distinct. Use `TimeProof::verify` with P11 archival policy,
independent trust and the entire file. A certification bounds the
covered statements even if the file has an uncertified suffix.
Check each judgment's `independent_time` before using the bound.
For a projection require the original P3 state and the independently
accepted P10 selection for that audience. Supply `previous_graph`
separately if a transition cites a projected predecessor.

For confidential transfer seal the entire archive as one P8 blob.
Use `Delivery::observations` with the recipient grant and the exact
member pin. The inner read shares the remaining limits. A valid
outer signature cannot attest an inner statement. Archive or repack
the exact member bytes inside the authorized audience.

## Rotate or clone

Supply independent signing grants, strict P7 checkpoints and immutable
extent boundaries for both releases. Use `Release::admit_signed` with
only the required publishers. Keep a single enforced fence across
the source, private candidate and external witness. Retain the source
and the original signed objects under their retention policy.
Inspect `Error::Rejected` for the six acceptance dimensions, ordered
findings and any native read failure. Protect the signer evidence.

Take a current `Release::freeze` under that fence. If the old failed-open
counter is exhausted or unknown, use `Release::restore_export` with a
separately authenticated head and immutable image and manifest. It
recomputes the exact unsigned manifest and validates every image field.
The decision identifier and request are independent witness inputs.
No immutable image can establish either one on its own.

Use `Handoff::compare` with the independently authorized mapping.
For continuation, cover every element of each old and new field once.
Keep indexes increasing within each field. Copy preserves presence,
type, unit and dictionary. Explicit conversion fixes the old and new
value separately. A retained object must contain the exact source bytes.
A default or removal applies only to the named range. Both admitted
layouts check padding, unused bits and object references. An independent
clone instead uses an identical image and a distinct instance at epoch
zero without a migration.

The host implements `Installation`. Authorize the exact `Origin`, both
checkpoints and the key creation record under a durable grant. Compare
every element and value in the mapping to the independent policy.
Different rules can produce identical images. Require a unique grant
for each authorized transition and verify it again on restart.

Use `EpochKey::provisioned` to acquire an independent successor secret
and creation record from its atomic ledger. Verify the assignment across
all holders. Start with both allowances intact. Supply the previous key
for a live private rotation. Only an independently authenticated export
permits recovery without the old key. Use `Handoff::prepare` to initialize
the candidate with new entropy. Bind both file identities, the new
manifest and the exact candidate representation with `Handoff::bind`.

Before reserving, durably retain the exact prepared bytes independently
of the installation target. Use `Handoff::publish` to reserve the
transition and install the new file. Advance the witness only after the
installed representation and both initial banks verify. Retain the
journal and prepared bytes until reconciliation. After a lost reply
use `Handoff::reconcile` with the exact saved reservation. It can finish a reserved switch
or verify an already advanced one. It never installs another file.

If the exact reservation remains pending and the destination is known
to be absent or incomplete from that installation, reacquire the full
fence. Readmit both releases and compare the saved export and mapping.
Use `Handoff::resume_installation` with the original record and retained
bytes. Verify the entire prepared representation, head and both banks
before installing. Recheck the destination and reservation at the write.
A failed fetch, short read or damaged complete file cannot establish
permission to overwrite. Never regenerate the candidate on restart.

If no matching reservation or advanced witness is available, keep
both files fenced. Resume the source only after verifying its old
authority, bytes and absence of a pending reservation independently.
Keep the returned `Evidence` within the authorized verifier. It identifies
both strict admissions, the comparison, the source current at reservation,
the verified installation, the witness state and the cumulative meter.
Release dependent effects only under a separate grant after agreement.

## Key custody

Provide fresh entropy and an independent epoch key for private writes.
Return one complete 32-byte cryptographic salt per slot from the
`entropy` callback. Report a source failure with `RandomnessError`.
Implement `Reservations` on durable atomic storage shared by every holder
of the same secret outside the file's rollback domain. Reserve all slot
encryptions before using any salt. Never refund them. Reserve a possible
failed open before each authentication. Refund only a verified success.
Loss of an acknowledgement consumes that reservation. Deliver allowance
warnings and private decision losses only to the custodian.

Exhausted encryption allowance permits authenticated recovery and freeze.
An unknown or exhausted failed-open allowance blocks authentication.
Use an independently verified immutable export in that case. Clearing
a field cannot erase its old values from another bank or retained copy.

## Limits and measurement

Supply a separate `Meter` for each operation. Inspect `limits` and
`charges` even on refusal. Meter revision 1 charges input and recovery
bytes before the host read, work before allocating the read buffer, then
slot visits, hashes, decoded bytes and field checks as encountered.
For signed admission, charge the prefix digest, held key identifiers,
signature subjects, the composite representative and each attempted
component in verification order. Charge the exact policy checkpoint
message before comparison. The whole reader enforces its own P7 limits.
Private delivery deducts outer read charges from the shared P7 limits
before admitting the inner release. Charge the P12 meter for both inputs
and the verified member. For each held recipient wrap charge the KEM,
recipient identifier, HPKE derivations and wrap opening. A successful
unwrap also charges the segment key derivation. A directly held key
is already derived. Charge each P8 opening and the following commitment
check separately, including associated data. Repeat the charges for
any opening during replay of a named commit. Before each release, graph
or predecessor replay, charge one work unit per encoded byte from the
run opener through the commit, per byte of any required healing witness
and per decoded, formed or rebuilt byte charged in that run by P7.
Before reserving a switch, price the write and replay the exact charge
order of the candidate walk for the durable reread. Layout compilation
reserves comparison work for possible overlap candidates. The working
file allocation bound includes both banks, envelope overhead and private
padding. Work units include these conservative bounds.

Each P1 payload digest and identifier is a separate hash. A private slot
also charges extraction, three expansion blocks, the commitment and the
cipher with associated data. Authentication failure can stop before the
cipher. Publication charges the entire logical image, directory and
all repeated verification reads. The publication byte count includes
each changed payload and its two 32-byte integrity fields, plus those of
the new decision. Account for host reads, writes, journal storage and
durability separately.
