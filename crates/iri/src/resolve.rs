// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC-3986 §5 reference resolution (strict mode) over [`Iri`] components.
//!
//! Implements the §5.2.2 "Transform References" algorithm, §5.2.3 "Merge Paths",
//! §5.2.4 "Remove Dot Segments", and §5.3 recomposition. The base must be
//! absolute (§5.2.1) — a relative base is a hard [`IriError::NonAbsoluteBase`].

use crate::error::{IriError, Result};
use crate::parse::{Components, Iri, IriReadError, Scanned, parse_owned_with_memory};
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};

impl Components<'_> {
    /// The all-undefined reference: RFC-3986 §4.4's same-document reference `""`,
    /// which `parse` cannot produce because it is not a standalone IRI.
    fn same_document() -> Self {
        Self {
            scheme: None,
            authority: None,
            path: "",
            query: None,
            fragment: None,
        }
    }

    /// §5.3 component recomposition.
    fn recompose<S: Admission + ?Sized>(
        &self,
        directory: &str,
        memory: &mut Memory<'_, S>,
    ) -> core::result::Result<String, StorageError> {
        // Exact-fit buffer from the known part lengths: one allocation per
        // recompose instead of the amortized-doubling reallocs of `String::new()`.
        // A directory ends in '/' and only precedes a rootless reference.
        // The first two slashes of a guarded path can never straddle that join.
        let start = if directory.is_empty() {
            self.path
        } else {
            directory
        };
        let guard = recomposition_guard(self.scheme.is_some(), self.authority.is_some(), start);
        let mut capacity = self
            .path
            .len()
            .checked_add(directory.len())
            .and_then(|len| len.checked_add(guard.len()))
            .ok_or(StorageError::SizeOverflow)?;
        for (part, delimiter) in [
            (self.scheme, 1),
            (self.authority, 2),
            (self.query, 1),
            (self.fragment, 1),
        ] {
            if let Some(part) = part {
                capacity = capacity
                    .checked_add(part.len())
                    .and_then(|bytes| bytes.checked_add(delimiter))
                    .ok_or(StorageError::SizeOverflow)?;
            }
        }
        let mut out = String::new();
        memory.reserve_string(&mut out, capacity)?;
        if let Some(s) = &self.scheme {
            out.push_str(s);
            out.push(':');
        }
        if let Some(a) = &self.authority {
            out.push_str("//");
            out.push_str(a);
        }
        out.push_str(guard);
        out.push_str(directory);
        out.push_str(self.path);
        if let Some(q) = &self.query {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = &self.fragment {
            out.push('#');
            out.push_str(f);
        }
        Ok(out)
    }
}

impl Iri {
    /// Resolve `reference` against `self` as base, returning a new absolute
    /// [`Iri`] (RFC-3986 §5.2, strict). `self` must have a scheme.
    ///
    /// # Examples
    ///
    /// ```rust
    /// let base = purrdf_iri::parse("http://example.org/a/b/c?q")?;
    ///
    /// // Relative path references merge and dot-normalize (RFC-3986 §5.4).
    /// assert_eq!(base.resolve("d")?.as_str(), "http://example.org/a/b/d");
    /// assert_eq!(base.resolve("../d")?.as_str(), "http://example.org/a/d");
    /// assert_eq!(base.resolve("/d")?.as_str(), "http://example.org/d");
    ///
    /// // The empty reference is the same-document reference (query kept).
    /// assert_eq!(base.resolve("")?.as_str(), "http://example.org/a/b/c?q");
    ///
    /// // An absolute reference replaces the base entirely.
    /// assert_eq!(
    ///     base.resolve("https://example.org/x")?.as_str(),
    ///     "https://example.org/x"
    /// );
    /// # Ok::<(), purrdf_iri::IriError>(())
    /// ```
    pub fn resolve(&self, reference: &str) -> Result<Self> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        resident_result(self.resolve_with_memory(reference, &mut memory))
    }

    /// Resolve through the same RFC algorithm under original physical admission.
    ///
    /// Returned text and lexical errors remain charged to `memory` until their
    /// caller destroys them or transfers its original account into publication.
    ///
    /// # Errors
    /// Returns the original IRI error or typed physical storage refusal.
    pub fn resolve_with_memory<S: Admission + ?Sized>(
        &self,
        reference: &str,
        memory: &mut Memory<'_, S>,
    ) -> core::result::Result<Self, IriReadError> {
        if !self.has_scheme() {
            return Err(IriError::NonAbsoluteBase(memory.string(self.as_str())?).into());
        }
        // An EMPTY reference is the valid "same-document reference" (RFC-3986
        // §4.4 / §5.4.1 `"" = base`) — it is not a standalone IRI, so `parse`
        // (rightly) rejects it, but resolution must accept it as all-undefined.
        let parts = if reference.is_empty() {
            Components::same_document()
        } else {
            Scanned::parse(reference, memory)?.components()
        };
        self.resolve_components(parts, memory)
    }

    /// Transform an already validated reference against an absolute base.
    /// Reparse the final text to validate its grammar and recover its spans.
    pub(crate) fn resolve_components<'a, S: Admission + ?Sized>(
        &'a self,
        mut parts: Components<'a>,
        memory: &mut Memory<'_, S>,
    ) -> core::result::Result<Self, IriReadError> {
        debug_assert!(self.has_scheme());
        let mut directory = "";
        // RFC 3986 §5.2.2. An empty reference path inherits the base path verbatim,
        // even when the base contains literal dot segments.
        if parts.scheme.is_none() {
            parts.scheme = self.scheme();
            if parts.authority.is_none() {
                parts.authority = self.authority();
                if parts.path.is_empty() {
                    parts.path = self.path();
                    parts.query = parts.query.or_else(|| self.query());
                    return parse_owned_with_memory(parts.recompose("", memory)?, memory);
                }
                if !parts.path.starts_with('/') {
                    directory = self.merge_directory();
                }
            }
        }
        let text = if has_dot_segment(directory) || has_dot_segment(parts.path) {
            let path = remove_dot_segments_with_memory(directory, parts.path, memory)?;
            let normalized = Components {
                path: &path,
                ..parts
            };
            let result = normalized.recompose("", memory);
            memory.release_string(path)?;
            result?
        } else {
            parts.recompose(directory, memory)?
        };
        parse_owned_with_memory(text, memory)
    }

    /// RFC 3986 §5.2.3. The merge contributes only this borrowed prefix.
    fn merge_directory(&self) -> &str {
        let path = self.path();
        if path.is_empty() && self.authority().is_some() {
            "/"
        } else {
            path.rfind('/').map_or("", |slash| &path[..=slash])
        }
    }
}

pub(crate) fn resident_result<T>(result: core::result::Result<T, IriReadError>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(IriReadError::Lexical(error)) => Err(error),
        Err(IriReadError::Storage(error)) => panic!("resident IRI storage failed: {error}"),
    }
}

/// The two RFC-3986 path repairs (§3.3 and §4.2), applied at recomposition (§5.3),
/// in one place. The returned
/// prefix is applied AFTER dot-segment removal, where the text is rebuilt. A
/// second normalization drops it again and then re-applies it, so the guarded
/// form is a fixed point: `remove_dot_segments` strips `/.` and a leading `./`,
/// and `collapse_unresolved_dot_segments` drops the `.` of a leading `./`. It is
/// empty when no repair is needed.
///
/// * `"/."` (§3.3): with no authority a path may not begin with `//`, or the text
///   would read as `scheme://...` and turn the path into an authority.
/// * `"./"` (§4.2 `path-noscheme`): with no scheme and no authority, the first
///   segment of a rootless path may not contain `:`, or it would read as a scheme.
pub(crate) fn recomposition_guard(
    has_scheme: bool,
    has_authority: bool,
    path: &str,
) -> &'static str {
    if has_authority {
        ""
    } else if path.starts_with("//") {
        "/."
    } else if !has_scheme && first_segment_has_colon(path) {
        "./"
    } else {
        ""
    }
}

/// `true` iff the first segment of a rootless `path` contains a `:`.
fn first_segment_has_colon(path: &str) -> bool {
    !path.starts_with('/') && path.split('/').next().is_some_and(|seg| seg.contains(':'))
}

fn has_dot_segment(path: &str) -> bool {
    path.as_bytes().contains(&b'.') && path.split('/').any(|segment| matches!(segment, "." | ".."))
}

/// Remove dot segments from a single path for syntax normalization.
pub(crate) fn remove_dot_segments(path: &str) -> String {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    remove_dot_segments_with_memory("", path, &mut memory).expect("resident path storage")
}

/// RFC 3986 §5.2.4 over the logical merge of a directory and a path.
/// The directory's final slash separates the two inputs. Other empty
/// segments, including the last one in the path, are significant.
fn remove_dot_segments_with_memory<S: Admission + ?Sized>(
    directory: &str,
    path: &str,
    memory: &mut Memory<'_, S>,
) -> core::result::Result<String, StorageError> {
    debug_assert!(directory.is_empty() || directory.ends_with('/'));
    let mut out = String::new();
    let len = directory
        .len()
        .checked_add(path.len())
        .ok_or(StorageError::SizeOverflow)?;
    memory.reserve_string(&mut out, len)?;
    // The first ordinary segment starts the output. Before it, cases A and D
    // discard leading dots. A leading slash counts as an empty first segment.
    let mut started = false;
    let mut trailing_slash = false;
    let mut append = |segment: &str| match segment {
        "." | ".." => {
            if started && segment == ".." {
                pop_last_segment(&mut out);
            }
            trailing_slash = started;
        }
        _ => {
            if started {
                out.push('/');
            }
            out.push_str(segment);
            started = true;
            trailing_slash = false;
        }
    };
    for segment in directory.split_terminator('/') {
        append(segment);
    }
    for segment in path.split('/') {
        append(segment);
    }
    // Cases B and C leave a slash even at the end of the path.
    if trailing_slash {
        out.push('/');
    }
    Ok(out)
}

/// RFC-3986 §6.2.2.3 for a path that has NOT been resolved: the rootless path of a
/// reference with neither scheme nor authority (`path` is non-empty and does not
/// begin with `/`).
///
/// §5.2.4 is defined on a path already merged with a base (§4.1: dot segments
/// exist for relative references and are removed by resolution). Applied to such
/// a reference on its own it discards the segments only a base can interpret, so
/// this keeps them. The result resolves to the same IRI as `path` against every
/// absolute base. Only a literal `.` or `..` is a dot segment here, as in
/// resolution; the caller keeps a segment that merely decodes to one encoded.
///
/// * a `.` segment is dropped, and a `..` removes the segment before it;
/// * a `..` with nothing before it to remove is kept (`../a`), because it names
///   the base's parent;
/// * the first segment the reference itself contributes is never removed
///   (`a/../b` is kept): against a base whose path has no directory part, §5.2.4
///   turns that pair into a leading `/`, which no shorter spelling reproduces;
/// * a final `.` or `..` leaves the directory form (`a/.` is `a/`, `.` and `./`
///   are `.`, `../` is `..`), which is distinct from the empty path that names
///   the base document itself;
/// * a result that would begin with `/` keeps a `./` prefix, so that an empty
///   first segment (`.//x`) does not become an absolute-path reference.
pub(crate) fn collapse_unresolved_dot_segments(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    // `kept[..floor]` are literal `..` segments (and the retained first segment
    // before one): nothing below `floor` may be removed.
    let mut floor = 0;
    // The reference's first own segment sits at `kept[floor]` and is protected.
    let mut first_is_protected = false;
    let mut seen_segment = false;
    // A final dot segment behaves as that segment followed by an empty one.
    let directory_end = path
        .rsplit('/')
        .next()
        .filter(|last| matches!(*last, "." | ".."))
        .map(|_| "");
    for segment in path.split('/').chain(directory_end) {
        match segment {
            "." => {}
            ".." => {
                if kept.len() > floor + usize::from(first_is_protected) {
                    kept.pop();
                } else {
                    kept.push("..");
                    floor = kept.len();
                    first_is_protected = false;
                }
            }
            other => {
                if !seen_segment {
                    seen_segment = true;
                    first_is_protected = true;
                }
                kept.push(other);
            }
        }
    }
    // `..` and `../` resolve alike; the shorter form is the normal one.
    if let [.., "..", ""] = kept.as_slice() {
        kept.pop();
    }
    let joined = kept.join("/");
    if joined.is_empty() {
        ".".to_owned()
    } else if joined.starts_with('/') {
        format!("./{joined}")
    } else {
        joined
    }
}

/// Pop the trailing segment (and its preceding '/') from the output buffer — the
/// §5.2.4 case-C operation.
fn pop_last_segment(out: &mut String) {
    if let Some(slash) = out.rfind('/') {
        out.truncate(slash);
    } else {
        out.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::remove_dot_segments;
    use crate::{BaseIri, BaseOrigin, BaseScope, IriReadError, parse};
    use purrdf_lex::allocation::{Ceiling, Memory, StorageError};

    /// A relative reference without dot segments needs only its result budget.
    #[test]
    fn scoped_resolution_fits_the_exact_output_budget() {
        let base = BaseIri::parse("https://example.org/a/doc").unwrap();
        let scope = BaseScope::rooted(base, BaseOrigin::Caller);
        let expected = "https://example.org/a/é.ttl?#";
        let mut limit = Ceiling(expected.len() - 1);
        let mut memory = Memory::new(&mut limit);
        assert!(matches!(
            scope.resolve_with_memory("é.ttl?#", &mut memory),
            Err(IriReadError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(memory.admitted_bytes(), 0);
        memory.admission_mut().0 = expected.len();
        let iri = scope.resolve_with_memory("é.ttl?#", &mut memory).unwrap();
        assert_eq!(iri, parse(expected).unwrap());
        assert_eq!(memory.admitted_bytes(), iri.owned_text_bytes());
    }

    /// Only a merged path normalizes dot segments in the base directory.
    #[test]
    fn resolution_distinguishes_inherited_and_merged_paths() {
        let base = parse("https://example.org/a/../b/doc").unwrap();
        assert_eq!(base.resolve("#x").unwrap().path(), "/a/../b/doc");
        assert_eq!(base.resolve("item").unwrap().path(), "/b/item");
    }

    /// The literal §5.2.4 input and output buffers define the expected bytes.
    fn remove_dot_segments_owned_reference(path: &str) -> String {
        let mut input = path.to_owned();
        let mut out = String::with_capacity(path.len());
        while !input.is_empty() {
            if let Some(rest) = input.strip_prefix("../") {
                input = rest.to_owned();
            } else if let Some(rest) = input.strip_prefix("./") {
                input = rest.to_owned();
            } else if let Some(rest) = input.strip_prefix("/./") {
                input = format!("/{rest}");
            } else if input == "/." {
                "/".clone_into(&mut input);
            } else if let Some(rest) = input.strip_prefix("/../") {
                super::pop_last_segment(&mut out);
                input = format!("/{rest}");
            } else if input == "/.." {
                super::pop_last_segment(&mut out);
                "/".clone_into(&mut input);
            } else if input == "." || input == ".." {
                input.clear();
            } else {
                let start = usize::from(input.starts_with('/'));
                let seg_end = match input[start..].find('/') {
                    Some(i) => start + i,
                    None => input.len(),
                };
                out.push_str(&input[..seg_end]);
                input.drain(..seg_end);
            }
        }
        out
    }

    #[test]
    fn split_paths_match_rfc_dot_removal_at_every_directory_boundary() {
        for path in [
            "",
            "/",
            ".",
            "..",
            "/.",
            "/..",
            "./",
            "../",
            "/./",
            "/../",
            "a",
            "/a",
            "a/",
            "/a/",
            "/a/b/c/./../../g",
            "mid/content=5/../6",
            "/b/c/../../../g",
            "../../a/./b/../c",
            "/a/./b/./c/.",
            "/a/../../b/..",
            "a/b/c/..",
            "./a/../b/./c/../d",
            "/./a/./b/./",
            "/../a",
            "..a/b..",
            "/.a/..b/.../a..",
            "/a//b/../c",
            "//a/../b",
            "/ü/../ö/./ä",
        ] {
            let expected = remove_dot_segments_owned_reference(path);
            assert_eq!(remove_dot_segments(path), expected, "path = {path:?}");
            for (slash, _) in path.match_indices('/') {
                let (directory, suffix) = path.split_at(slash + 1);
                let mut resident = super::Resident;
                let actual = super::remove_dot_segments_with_memory(
                    directory,
                    suffix,
                    &mut Memory::new(&mut resident),
                )
                .unwrap();
                assert_eq!(
                    actual, expected,
                    "directory = {directory:?}, suffix = {suffix:?}"
                );
            }
        }
    }
}
