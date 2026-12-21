# Working state

Use [P12](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/v2/P12.md)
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

## Publish and reconcile

The host implements `Storage`. It must exclude other writers, readers
and replacements across the complete operation. Enforce the fence on every
write, including delayed writes after revocation. Refuse an incapable
backend before mutation. Keep a stable identity and extent, protect the
certified prefix, and ensure interruption cannot alter adjacent bytes.
A timed lease or an advisory lock alone cannot supply these guarantees.

Pass a unique invocation and the original expected generation in a
`Request`. Order changes by field and element without duplicates.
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
any opening during replay of a named commit.
Before reserving a switch, price the write and replay the exact charge
order of the candidate walk for the durable reread. Layout compilation
reserves comparison work for possible overlap candidates. The working
file allocation bound includes both banks, envelope overhead and private
padding. Work units include these conservative bounds.

Each P1 payload digest and identifier is a separate hash. A private slot
also charges extraction, three expansion blocks, the commitment and the
cipher with associated data. Authentication failure can stop before the
cipher. Publication hashes the entire logical image and directory and
charges all verification reads again. The publication byte count includes
each changed payload and its two 32-byte integrity fields, plus those of
the new decision. Account for host reads, writes, journal storage and
durability separately.
