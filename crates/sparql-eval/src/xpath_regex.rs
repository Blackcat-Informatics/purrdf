// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selected pattern laws at the SPARQL expression boundary.
use std::borrow::Cow;
use std::hash::BuildHasher;
use std::marker::PhantomData;
#[cfg(test)]
use std::sync::Arc;

use purrdf_core::small::Shared;
use purrdf_core::xsd_regex::xpath;
use purrdf_core::{DatasetView, RdfTextDirection, TermValue};
use purrdf_iri::vocab::rdf::{DIR_LANG_STRING, LANG_STRING};
use purrdf_lex::allocation::StorageError;
use purrdf_xsd::datatype::XSD_STRING;

use crate::error::{NativeDiagnostic, NativeDiagnosticKind};
use crate::eval::EvalCtx;
use crate::plan_cache::BoundedCache;
use crate::workspace::LexicalFrame;
use crate::{EvalError, WorkspaceCapability, WorkspaceTerm};

/// Immutable configuration copied into every evaluator context and worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) profile: xpath::Profile,
    pub(crate) limits: xpath::Limits,
}

impl Selection {
    pub(crate) const fn new(profile: xpath::Profile, limits: xpath::Limits) -> Self {
        Self { profile, limits }
    }
    pub(crate) const fn parts(selection: Option<Self>) -> Option<(xpath::Profile, xpath::Limits)> {
        match selection {
            Some(selection) => Some((selection.profile, selection.limits)),
            None => None,
        }
    }
}

trait FailureOwner {
    fn take_failure(&mut self) -> Option<EvalError>;
    fn workspace(&self) -> &WorkspaceCapability;
    fn storage_error(&mut self, error: StorageError) -> EvalError;
}
impl FailureOwner for LexicalFrame {
    fn take_failure(&mut self) -> Option<EvalError> {
        Self::take_failure(self)
    }
    fn workspace(&self) -> &WorkspaceCapability {
        Self::workspace(self)
    }
    fn storage_error(&mut self, error: StorageError) -> EvalError {
        Self::storage_error(self, error, "native XPath storage")
    }
}
impl FailureOwner for (LexicalFrame, LexicalFrame) {
    fn take_failure(&mut self) -> Option<EvalError> {
        self.0.take_failure().or_else(|| self.1.take_failure())
    }
    fn workspace(&self) -> &WorkspaceCapability {
        self.0.workspace()
    }
    fn storage_error(&mut self, error: StorageError) -> EvalError {
        self.0.storage_error(error, "native XPath storage")
    }
}

// Operational errors have no owned text. Syntax text remains in the native
// carrier and dies before its original account; it is only an expression error.
struct ErrorPublication<T>(PhantomData<fn() -> T>);
impl<T> ErrorPublication<T> {
    const fn new() -> Self {
        Self(PhantomData)
    }
}
impl<T, S: FailureOwner> xpath::Publication<xpath::Error, S> for ErrorPublication<T> {
    type Output = Option<T>;
    type Error = EvalError;
    fn publish(
        self,
        value: &mut Option<xpath::Error>,
        storage: &mut S,
    ) -> Result<Option<T>, EvalError> {
        if let Some(error) = storage.take_failure() {
            return Err(error);
        }
        match value.as_ref().expect("native error remains enclosed") {
            xpath::Error::Resource(refusal) => Err(EvalError::XPathRegex(xpath::Error::Resource(
                refusal.clone(),
            ))),
            xpath::Error::Allocation { resource, units } => {
                Err(EvalError::XPathRegex(xpath::Error::Allocation {
                    resource: *resource,
                    units: *units,
                }))
            }
            xpath::Error::Storage(error) => Err(storage.storage_error(*error)),
            xpath::Error::Flags { .. }
            | xpath::Error::CompatibilityFlags { .. }
            | xpath::Error::CompatibilitySource { .. }
            | xpath::Error::Syntax { .. }
            | xpath::Error::EmptyMatch
            | xpath::Error::Replacement(_) => Ok(None),
            _ => Err(NativeDiagnostic::error(
                NativeDiagnosticKind::Internal,
                "unclassified native XPath failure",
                storage.workspace(),
            )),
        }
    }
}

// Replace NativeProgram through the Cache/Program declarations at their real
// existing home; reuse the shipping FailureOwner/ErrorPublication unchanged
// except classifying CompatibilityFlags/CompatibilitySource as lexical.
#[derive(Debug)]
enum NativePattern {
    Dated(xpath::CompiledPattern),
    Compatibility(xpath::CompatibilityPattern),
}

impl NativePattern {
    fn matches_source(&self, profile: Option<xpath::Profile>, pattern: &str, flags: &str) -> bool {
        match (self, profile) {
            (Self::Dated(value), Some(profile)) => value.matches_source(profile, pattern, flags),
            (Self::Compatibility(value), None) => value.matches_source(pattern, flags),
            _ => false,
        }
    }
    fn admit(&self, limits: xpath::Limits) -> Result<(), xpath::Error> {
        match self {
            Self::Dated(value) => value.admit(limits),
            Self::Compatibility(value) => value.admit(limits),
        }
    }
    #[expect(
        clippy::result_large_err,
        reason = "the original native error and allocation frame return inline; boxing after physical refusal would require another allocation"
    )]
    fn is_match_with_storage(
        &self,
        input: &str,
        limits: xpath::Limits,
        storage: LexicalFrame,
    ) -> Result<xpath::OwnedPatternValue<bool, LexicalFrame>, xpath::OwnedPatternError<LexicalFrame>>
    {
        match self {
            Self::Dated(value) => value.is_match_with_storage(input, limits, storage),
            Self::Compatibility(value) => value.is_match_with_storage(input, limits, storage),
        }
    }
    #[expect(
        clippy::result_large_err,
        reason = "matcher and output frames retain their original grants on error; boxing a refusal would allocate after admission has already failed"
    )]
    fn replace_all_with_storage<'h>(
        &self,
        input: &'h str,
        replacement: &str,
        limits: xpath::Limits,
        matcher: LexicalFrame,
        output: LexicalFrame,
    ) -> Result<
        xpath::OwnedReplacement<'h, LexicalFrame, LexicalFrame>,
        xpath::OwnedPatternError<(LexicalFrame, LexicalFrame)>,
    > {
        match self {
            Self::Dated(value) => {
                value.replace_all_with_storage(input, replacement, limits, matcher, output)
            }
            Self::Compatibility(value) => {
                value.replace_all_with_storage(input, replacement, limits, matcher, output)
            }
        }
    }
}

pub(crate) struct NativeProgram {
    // Both public law carriers delegate to one program body. The payload dies
    // before the original compiler/control grant, including a shallow clone.
    pattern: NativePattern,
    storage: LexicalFrame,
}
impl std::fmt::Debug for NativeProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProgram")
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}
struct ProgramPublication<T> {
    wrap: fn(T) -> NativePattern,
}
impl<T> xpath::Publication<T, LexicalFrame> for ProgramPublication<T> {
    type Output = Shared<NativeProgram>;
    type Error = EvalError;
    fn publish(
        self,
        value: &mut Option<T>,
        storage: &mut LexicalFrame,
    ) -> Result<Self::Output, EvalError> {
        let control = Shared::<NativeProgram>::allocation_layout().size();
        let total = storage
            .admitted_bytes()
            .checked_add(control)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        storage.resize_live(total)?;
        let workspace = storage.workspace().clone();
        // The final control is allocated before either original owner is
        // removed. The factory only moves the payload and original grant.
        Shared::try_new_with(|| NativeProgram {
            pattern: (self.wrap)(value.take().expect("native program remains enclosed")),
            storage: std::mem::replace(storage, LexicalFrame::new(&workspace)),
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "native XPath shared program",
        })
    }
}

fn compile_owned(
    profile: xpath::Profile,
    pattern: &str,
    flags: &str,
    limits: xpath::Limits,
    workspace: &WorkspaceCapability,
) -> Result<Option<Shared<NativeProgram>>, EvalError> {
    let publication = ProgramPublication {
        wrap: NativePattern::Dated,
    };
    match xpath::compile_with_storage(
        profile,
        pattern,
        flags,
        limits,
        LexicalFrame::new(workspace),
    ) {
        Ok(compiled) => compiled.publish_with(publication).map(Some),
        Err(error) => error.publish_with(ErrorPublication::new()),
    }
}

fn compile_compatibility_owned(
    pattern: &str,
    flags: &str,
    limits: xpath::Limits,
    workspace: &WorkspaceCapability,
) -> Result<Option<Shared<NativeProgram>>, EvalError> {
    let publication = ProgramPublication {
        wrap: NativePattern::Compatibility,
    };
    match xpath::compile_compatibility_with_storage(
        pattern,
        flags,
        limits,
        LexicalFrame::new(workspace),
    ) {
        Ok(compiled) => compiled.publish_with(publication).map(Some),
        Err(error) => error.publish_with(ErrorPublication::new()),
    }
}

/// Successful programs only; full original source/flags/law are rechecked.
pub(crate) type Cache = BoundedCache<u64, Shared<NativeProgram>>;

#[derive(Clone)]
pub(crate) struct Program {
    compiled: Shared<NativeProgram>,
    limits: xpath::Limits,
}

impl Program {
    fn new(compiled: Shared<NativeProgram>, limits: xpath::Limits) -> Self {
        Self { compiled, limits }
    }
}

// Trusted one-step native String -> RDF literal publication. A borrowed Cow is
// copied under its own exact output account before taking the native carrier.
struct StringLiteralPublication<'a> {
    language: Option<&'a str>,
    direction: Option<RdfTextDirection>,
}
impl<'h> xpath::Publication<Cow<'h, str>, (LexicalFrame, LexicalFrame)>
    for StringLiteralPublication<'_>
{
    type Output = WorkspaceTerm;
    type Error = EvalError;
    fn publish(
        self,
        value: &mut Option<Cow<'h, str>>,
        storage: &mut (LexicalFrame, LexicalFrame),
    ) -> Result<WorkspaceTerm, EvalError> {
        if let Some(error) = storage.take_failure() {
            return Err(error);
        }
        let original = value.as_ref().expect("native replacement remains enclosed");
        let lexical_bytes = match original {
            Cow::Borrowed(text) => text.len(),
            Cow::Owned(text) => text.capacity(),
        };
        let direction = self.language.and(self.direction);
        let datatype = match (self.language, direction) {
            (Some(_), Some(_)) => DIR_LANG_STRING,
            (Some(_), None) => LANG_STRING,
            (None, _) => XSD_STRING,
        };
        let total = lexical_bytes
            .checked_add(datatype.len())
            .and_then(|bytes| bytes.checked_add(self.language.map_or(0, str::len)))
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        // All fallible payload/grant operations happen with the original Cow
        // and account intact. Existing Owned text is never copied or detached.
        storage.1.resize_live(total)?;
        let datatype = crate::workspace::string(datatype, "native replacement datatype")?;
        let language = self
            .language
            .map(|text| crate::workspace::string(text, "native replacement language"))
            .transpose()?;
        let borrowed = match original {
            Cow::Borrowed(text) => Some(crate::workspace::string(
                text,
                "native replacement lexical text",
            )?),
            Cow::Owned(_) => None,
        };
        // The datatype makes total nonzero, so the account exists even for an
        // empty replacement. Construction after both takes is infallible.
        storage.1.finish_term(|| {
            let lexical_form = match value.take().expect("native replacement remains enclosed") {
                Cow::Owned(text) => text,
                Cow::Borrowed(_) => borrowed.expect("borrowed lexical copy already constructed"),
            };
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            }
        })
    }
}

impl Program {
    #[inline(never)]
    pub(crate) fn is_match(
        &self,
        text: &str,
        workspace: &WorkspaceCapability,
    ) -> Result<Option<bool>, EvalError> {
        match self.compiled.pattern.is_match_with_storage(
            text,
            self.limits,
            LexicalFrame::new(workspace),
        ) {
            Ok(result) => Ok(Some(*result.value())),
            Err(error) => error.publish_with(ErrorPublication::new()),
        }
    }

    #[inline(never)]
    pub(crate) fn replace_literal(
        &self,
        text: &str,
        replacement: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
        workspace: &WorkspaceCapability,
    ) -> Result<Option<WorkspaceTerm>, EvalError> {
        match self.compiled.pattern.replace_all_with_storage(
            text,
            replacement,
            self.limits,
            LexicalFrame::new(workspace),
            LexicalFrame::new(workspace),
        ) {
            Ok(result) => result
                .publish_with(StringLiteralPublication {
                    language,
                    direction,
                })
                .map(Some),
            Err(error) => error.publish_with(ErrorPublication::new()),
        }
    }
}

/// Linked request verdicts retain successful native programs and their accounts.
#[derive(Clone)]
pub(crate) struct LinkedPattern {
    verdict: Result<Option<Program>, EvalError>,
}
impl LinkedPattern {
    pub(crate) fn link<D: DatasetView + Sync>(
        ctx: &mut EvalCtx<'_, D>,
        pattern: &str,
        flags: &str,
    ) -> Self {
        Self {
            verdict: cached(ctx, pattern, flags),
        }
    }
}

fn request(selection: Option<Selection>) -> (Option<xpath::Profile>, xpath::Limits) {
    selection.map_or(
        (None, xpath::Limits::without_presets()),
        |Selection { profile, limits }| (Some(profile), limits),
    )
}

#[inline(never)]
pub(crate) fn resolve<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    pattern: &str,
    flags: &str,
    linked: Option<&LinkedPattern>,
) -> Result<Option<Program>, EvalError> {
    let (profile, limits) = request(ctx.xpath_regex);
    limits
        .admit_pattern(pattern)
        .map_err(|refusal| EvalError::XPathRegex(refusal.into()))?;
    if let Some(linked) = linked
        && let Ok(Some(program)) = &linked.verdict
        && program
            .compiled
            .pattern
            .matches_source(profile, pattern, flags)
    {
        program
            .compiled
            .pattern
            .admit(limits)
            .map_err(EvalError::XPathRegex)?;
        return Ok(Some(Program::new(program.compiled.clone(), limits)));
    }
    // Request failures are not artifacts. A changed law/current request or a
    // failed original request is resolved again in the current physical owner.
    cached(ctx, pattern, flags)
}

fn cached<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    pattern: &str,
    flags: &str,
) -> Result<Option<Program>, EvalError> {
    let (profile, limits) = request(ctx.xpath_regex);
    limits
        .admit_pattern(pattern)
        .map_err(|refusal| EvalError::XPathRegex(refusal.into()))?;
    // Original flags are compared after lookup. The hint cannot select another
    // source or law, and no per-row owned pattern/flag key is allocated.
    let key = purrdf_hash::fixed::FixedState::default().hash_one((profile, pattern));
    if let Some(compiled) = ctx.xpath_regex_cache.get(&key)
        && compiled.pattern.matches_source(profile, pattern, flags)
    {
        compiled
            .pattern
            .admit(limits)
            .map_err(EvalError::XPathRegex)?;
        return Ok(Some(Program::new(compiled, limits)));
    }
    let compiled = match profile {
        Some(profile) => compile_owned(profile, pattern, flags, limits, &ctx.growth)?,
        None => compile_compatibility_owned(pattern, flags, limits, &ctx.growth)?,
    };
    let Some(compiled) = compiled else {
        return Ok(None);
    };
    let bytes = compiled
        .storage
        .admitted_bytes()
        .checked_add(size_of::<u64>())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    ctx.xpath_regex_cache
        .insert_admitted(key, compiled.clone(), bytes, &ctx.growth)?;
    Ok(Some(Program::new(compiled, limits)))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use purrdf_core::term_fixture::empty_dataset;
    use xpath::{Limits, Profile, Resource};

    #[test]
    fn a_linked_program_admits_current_limits_in_a_fresh_execution_context() {
        let data = empty_dataset();
        let mut original = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, Limits::new());
        let linked = LinkedPattern::link(&mut original, "^(a|b)$", "");
        let mut current = EvalCtx::new(&*data).with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::CompileSteps, 0),
        );
        assert_eq!(current.xpath_regex_cache.stats().entries, 0);
        assert_eq!(
            resolve(&mut current, "^(a|b)$", "", Some(&linked))
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        assert_eq!(current.xpath_regex_cache.stats().entries, 0);
        for resource in [
            Resource::PatternBytes,
            Resource::ProgramNodes,
            Resource::CompileSlots,
        ] {
            current = EvalCtx::new(&*data)
                .with_xpath_regex(Profile::Xpath31, Limits::new().with(resource, 0));
            assert_eq!(
                resolve(&mut current, "^(a|b)$", "", Some(&linked))
                    .err()
                    .unwrap()
                    .code(),
                Some(resource.code())
            );
        }
        current = EvalCtx::new(&*data).with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::MatchSteps, 0),
        );
        assert_eq!(
            resolve(&mut current, "^(a|b)$", "", Some(&linked))
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap_err()
                .code(),
            Some(Resource::MatchSteps.code())
        );
    }

    #[test]
    fn a_linked_refusal_does_not_hide_a_later_admitted_program() {
        let data = empty_dataset();
        let low = Limits::new().with(Resource::CompileSteps, 0);
        let mut ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, low);
        let linked = LinkedPattern::link(&mut ctx, "a", "");
        assert_eq!(
            linked.verdict.as_ref().err().unwrap().code(),
            Some(Resource::CompileSteps.code())
        );
        ctx = ctx.with_xpath_regex(Profile::Xpath31, Limits::new());
        resolve(&mut ctx, "a", "", None).unwrap().unwrap();
        ctx = ctx.with_xpath_regex(Profile::Xpath31, low);
        assert_eq!(
            resolve(&mut ctx, "a", "", Some(&linked))
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
    }

    #[test]
    fn reused_native_program_rechecks_storage_and_gets_fresh_execution_fuel() {
        let data = empty_dataset();
        let mut ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, Limits::new());
        assert_eq!(
            resolve(&mut ctx, "(a|ab)", "", None)
                .unwrap()
                .unwrap()
                .is_match("ab", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        for resource in [
            Resource::PatternBytes,
            Resource::ProgramNodes,
            Resource::CompileSlots,
        ] {
            ctx = ctx.with_xpath_regex(Profile::Xpath31, Limits::new().with(resource, 0));
            let error = resolve(&mut ctx, "(a|ab)", "", None).err().unwrap();
            assert_eq!(error.code(), Some(resource.code()));
        }
        ctx = ctx.with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::CompileSteps, 0),
        );
        // A cache hit admits stored source/program/storage without inventing work.
        assert_eq!(
            resolve(&mut ctx, "(a|ab)", "", None)
                .unwrap()
                .unwrap()
                .is_match("ab", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        ctx = ctx.with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::MatchSteps, 0),
        );
        let error = resolve(&mut ctx, "(a|ab)", "", None)
            .unwrap()
            .unwrap()
            .is_match("ab", &WorkspaceCapability::resident())
            .unwrap_err();
        assert_eq!(error.code(), Some(Resource::MatchSteps.code()));
    }

    #[test]
    fn linked_verdicts_are_rebound_when_the_profile_or_current_limits_change() {
        let data = empty_dataset();
        let mut ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, Limits::new());
        let linked = LinkedPattern::link(&mut ctx, "(?:a)", "");
        assert_eq!(
            resolve(&mut ctx, "(?:a)", "", Some(&linked))
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        ctx = ctx.with_xpath_regex(Profile::Xpath20, Limits::new());
        assert!(
            resolve(&mut ctx, "(?:a)", "", Some(&linked))
                .unwrap()
                .is_none()
        );
        ctx = ctx.with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::ProgramNodes, 0),
        );
        assert_eq!(
            resolve(&mut ctx, "(?:a)", "", Some(&linked))
                .err()
                .unwrap()
                .code(),
            Some(Resource::ProgramNodes.code())
        );
        let refused = LinkedPattern::link(&mut ctx, "a", "");
        ctx = ctx.with_xpath_regex(Profile::Xpath31, Limits::new());
        assert_eq!(
            resolve(&mut ctx, "a", "", Some(&refused))
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
    }

    #[test]
    fn syntax_and_resource_failures_never_become_a_native_cache_verdict() {
        let data = empty_dataset();
        let mut ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, Limits::new());
        assert!(resolve(&mut ctx, "[", "", None).unwrap().is_none());
        assert_eq!(ctx.xpath_regex_cache.stats().entries, 0);
        ctx = ctx.with_xpath_regex(
            Profile::Xpath31,
            Limits::new().with(Resource::CompileSteps, 0),
        );
        assert_eq!(
            resolve(&mut ctx, "[", "", None).err().unwrap().code(),
            Some(Resource::CompileSteps.code())
        );
        assert_eq!(ctx.xpath_regex_cache.stats().entries, 0);
        ctx = ctx.with_xpath_regex(Profile::Xpath31, Limits::new());
        assert!(resolve(&mut ctx, "[", "", None).unwrap().is_none());
    }

    #[test]
    fn lookup_hash_collisions_cannot_select_another_pattern_or_law() {
        let data = empty_dataset();
        let mut ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, Limits::new());
        let different = compile_owned(Profile::Xpath20, "z", "", Limits::new(), &ctx.growth)
            .unwrap()
            .unwrap();
        let key = purrdf_hash::fixed::FixedState::default().hash_one((Some(Profile::Xpath31), "a"));
        ctx.xpath_regex_cache
            .insert_admitted(
                key,
                different.clone(),
                different.storage.admitted_bytes(),
                &ctx.growth,
            )
            .unwrap();
        assert_eq!(
            resolve(&mut ctx, "a", "", None)
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            resolve(&mut ctx, "a", "i", None)
                .unwrap()
                .unwrap()
                .is_match("A", &WorkspaceCapability::resident())
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            resolve(&mut ctx, "a", "", None)
                .unwrap()
                .unwrap()
                .is_match("A", &WorkspaceCapability::resident())
                .unwrap(),
            Some(false)
        );
    }

    #[test]
    fn worker_and_function_children_inherit_the_selected_native_law() {
        let data = empty_dataset();
        let limits = Limits::new().with(Resource::MatchSteps, 0);
        let ctx = EvalCtx::new(&*data).with_xpath_regex(Profile::Xpath31, limits);
        for mut child in [
            ctx.fork_copy_for_test()
                .expect("resident worker owner admission"),
            ctx.child_for_user_fn().unwrap().unwrap(),
        ] {
            assert_eq!(child.xpath_regex(), Some((Profile::Xpath31, limits)));
            let error = resolve(&mut child, "a", "", None)
                .unwrap()
                .unwrap()
                .is_match("a", &WorkspaceCapability::resident())
                .unwrap_err();
            assert_eq!(error.code(), Some(Resource::MatchSteps.code()));
        }
    }
}

#[cfg(test)]
mod native_program_owner_fixtures {
    use super::*;
    use crate::workspace::QueryWorkspace;
    use purrdf_core::{
        SegmentedBuildLimits, SegmentedBuilder, SegmentedError, SegmentedReadLimits,
        SegmentedSession,
    };

    fn account() -> (SegmentedSession, QueryWorkspace<SegmentedError>, u64) {
        let limits = SegmentedBuildLimits::new(4096, 500_000, 4096, 512, 4).unwrap();
        let image = SegmentedBuilder::new(limits).unwrap().seal().unwrap();
        let source = SegmentedSession::open(
            Arc::new(image.provider()),
            image.receipt(),
            SegmentedReadLimits::new(1_000_000, 2, 2048, 20_000_000, 8),
        )
        .unwrap();
        let baseline = source.evidence().live_bytes();
        let control = QueryWorkspace::<SegmentedError>::control_bytes().unwrap();
        let reservation = source.reserve_owned_workspace(control).unwrap().unwrap();
        let workspace = QueryWorkspace::owned(reservation, 0).unwrap();
        (source, workspace, baseline)
    }

    #[test]
    fn native_program_clone_retains_the_original_compiler_and_control_owner() {
        let (source, workspace, baseline) = account();
        let capability = workspace.capability();
        let first = compile_owned(
            xpath::Profile::Xpath31,
            "(a|b){1,20}[c-z-[d-f]]",
            "i",
            xpath::Limits::new(),
            &capability,
        )
        .unwrap()
        .unwrap();
        let loaded = source.evidence().live_bytes();
        let cloned = first.clone();
        assert!(std::ptr::eq(&raw const *first, &raw const *cloned));
        assert_eq!(source.evidence().live_bytes(), loaded);
        drop(first);
        drop(capability);
        drop(workspace);
        assert_eq!(source.evidence().live_bytes(), loaded);
        assert!(cloned.pattern.matches_source(
            Some(xpath::Profile::Xpath31),
            "(a|b){1,20}[c-z-[d-f]]",
            "i"
        ));
        drop(cloned);
        assert_eq!(source.evidence().live_bytes(), baseline);
    }

    #[test]
    fn replacement_transfers_the_original_owned_utf8_and_output_grant() {
        let (source, workspace, baseline) = account();
        let capability = workspace.capability();
        let program = compile_owned(
            xpath::Profile::Xpath31,
            "(a)",
            "",
            xpath::Limits::new(),
            &capability,
        )
        .unwrap()
        .unwrap();
        let native = program
            .pattern
            .replace_all_with_storage(
                "aba",
                "$1é",
                xpath::Limits::new(),
                LexicalFrame::new(&capability),
                LexicalFrame::new(&capability),
            )
            .unwrap();
        let Cow::Owned(lexical) = native.value() else {
            panic!("replacement fixture owns output");
        };
        let original_pointer = lexical.as_ptr();
        let value = native
            .publish_with(StringLiteralPublication {
                language: Some("fr"),
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        let TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } = &*value
        else {
            unreachable!();
        };
        assert_eq!(lexical_form, "aébaé");
        assert_eq!(
            lexical_form.as_ptr(),
            original_pointer,
            "publication moves original text"
        );
        assert_eq!(datatype, DIR_LANG_STRING);
        assert_eq!(language.as_deref(), Some("fr"));
        assert_eq!(*direction, Some(RdfTextDirection::Rtl));
        drop(program);
        drop(capability);
        drop(workspace);
        assert!(source.evidence().live_bytes() > baseline);
        assert_eq!(lexical_form, "aébaé");
        drop(value);
        assert_eq!(source.evidence().live_bytes(), baseline);
    }

    #[test]
    fn borrowed_native_output_is_copied_before_the_original_account_is_removed() {
        let (_source, workspace, _) = account();
        let capability = workspace.capability();
        let program = compile_owned(
            xpath::Profile::Xpath31,
            "z",
            "",
            xpath::Limits::new(),
            &capability,
        )
        .unwrap()
        .unwrap();
        let text = String::from("aé");
        let native = program
            .pattern
            .replace_all_with_storage(
                &text,
                "unused",
                xpath::Limits::new(),
                LexicalFrame::new(&capability),
                LexicalFrame::new(&capability),
            )
            .unwrap();
        assert!(matches!(native.value(), Cow::Borrowed(_)));
        let value = native
            .publish_with(StringLiteralPublication {
                language: None,
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        let TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } = &*value
        else {
            unreachable!();
        };
        assert_eq!(lexical_form, "aé");
        assert_ne!(lexical_form.as_ptr(), text.as_ptr());
        assert_eq!(datatype, XSD_STRING);
        assert!(language.is_none());
        assert!(direction.is_none());
        drop(text);
        assert_eq!(lexical_form, "aé");
    }

    #[test]
    fn matcher_and_lexical_error_work_is_released_with_original_inputs_alive() {
        let (source, workspace, _) = account();
        let capability = workspace.capability();
        let compiled = compile_owned(
            xpath::Profile::Xpath31,
            "(a)",
            "",
            xpath::Limits::new(),
            &capability,
        )
        .unwrap()
        .unwrap();
        let baseline = source.evidence().live_bytes();
        let program = Program::new(compiled, xpath::Limits::new());
        assert_eq!(program.is_match("aba", &capability).unwrap(), Some(true));
        assert_eq!(source.evidence().live_bytes(), baseline);
        for pattern in ["[", "(?<bad>", "\\7"] {
            assert!(
                compile_owned(
                    xpath::Profile::Xpath31,
                    pattern,
                    "",
                    xpath::Limits::new(),
                    &capability
                )
                .unwrap()
                .is_none()
            );
            assert_eq!(source.evidence().live_bytes(), baseline);
        }
        assert!(
            program
                .replace_literal("aba", "$", None, None, &capability)
                .unwrap()
                .is_none()
        );
        assert_eq!(source.evidence().live_bytes(), baseline);
        assert!(workspace.take_failure().is_none());
    }
    // Insert inside existing native_program_owner_fixtures, reusing account().

    #[test]
    fn compatibility_program_clone_keeps_the_original_live_workspace() {
        let (source, workspace, baseline) = account();
        let capability = workspace.capability();
        let program = compile_compatibility_owned(
            "((a?)*)\\p{Lu}?",
            "i",
            xpath::Limits::without_presets(),
            &capability,
        )
        .unwrap()
        .unwrap();
        let loaded = source.evidence().live_bytes();
        let cloned = program.clone();
        assert!(std::ptr::eq(&raw const *program, &raw const *cloned));
        assert_eq!(source.evidence().live_bytes(), loaded);
        drop(program);
        drop(capability);
        drop(workspace);
        assert_eq!(source.evidence().live_bytes(), loaded);
        assert!(cloned.pattern.matches_source(None, "((a?)*)\\p{Lu}?", "i"));
        assert!(!cloned.pattern.matches_source(
            Some(xpath::Profile::Xpath31),
            "((a?)*)\\p{Lu}?",
            "i"
        ));
        drop(cloned);
        assert_eq!(source.evidence().live_bytes(), baseline);
    }

    #[test]
    fn compatibility_replacement_transfers_its_original_utf8_allocation_and_grant() {
        let (source, workspace, baseline) = account();
        let capability = workspace.capability();
        let program =
            compile_compatibility_owned("", "", xpath::Limits::without_presets(), &capability)
                .unwrap()
                .unwrap();
        let native = program
            .pattern
            .replace_all_with_storage(
                "aé",
                "|",
                xpath::Limits::without_presets(),
                LexicalFrame::new(&capability),
                LexicalFrame::new(&capability),
            )
            .unwrap();
        let Cow::Owned(text) = native.value() else {
            panic!("empty matches generate output");
        };
        let original_pointer = text.as_ptr();
        let result = native
            .publish_with(StringLiteralPublication {
                language: None,
                direction: None,
            })
            .unwrap();
        let TermValue::Literal { lexical_form, .. } = &*result else {
            unreachable!();
        };
        assert_eq!(lexical_form, "|a|é|");
        assert_eq!(lexical_form.as_ptr(), original_pointer);
        drop(program);
        drop(capability);
        drop(workspace);
        assert!(source.evidence().live_bytes() > baseline);
        assert_eq!(lexical_form, "|a|é|");
        drop(result);
        assert_eq!(source.evidence().live_bytes(), baseline);
    }

    #[test]
    fn compatibility_capacity_refusal_preserves_the_first_actual_source_cause() {
        let (source, workspace, _) = account();
        let capability = workspace.capability();
        let before = source.evidence().live_bytes();
        // The explicit fixture source allows 1 MB live. This request actually
        // exceeds that source profile; it is not a guessed parser allowance.
        assert!(matches!(
            capability.charge(2_000_000),
            Err(EvalError::WorkspaceStopped)
        ));
        let refused_live = source.evidence().live_bytes();
        assert!(
            refused_live <= before,
            "pressure may evict source-owned cached pages"
        );
        let failure = compile_compatibility_owned(
            "(?<bad>",
            "",
            xpath::Limits::without_presets(),
            &capability,
        )
        .unwrap_err();
        assert!(matches!(failure, EvalError::WorkspaceStopped));
        assert_eq!(source.evidence().live_bytes(), refused_live);
        assert!(
            matches!(
                workspace.take_failure(),
                Some(SegmentedError::Residency { .. })
            ),
            "original typed capacity cause must survive"
        );
        assert!(
            matches!(capability.charge(0), Err(EvalError::WorkspaceStopped)),
            "taking the cause cannot reopen admission"
        );
    }
}
