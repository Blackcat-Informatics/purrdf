// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one owner of Cargo and manifest evidence for the Cargo policy checks.
//!
//! Every Cargo request, git listing and committed file a check reads passes
//! through [`Evidence`], which runs or reads each identical input once per
//! invocation and keeps it for the remaining checks. Different requests stay
//! different inputs: the full graph, a platform-filtered graph, an all-features
//! graph, the no-dependency member list and each unit graph are separate keys.
//! Nothing is cached across invocations, so no stored state has to be proved
//! current. A failed request, malformed JSON or TOML and a missing field are
//! errors naming the request or file and the field; nothing falls back to a
//! guess from the manifest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::{fmt, io};

use purrdf_lex::json::{self, Value};
use thin_rust_error::StructuredError;

use crate::cargo_fuzz_policy;
use crate::toml;

/// The target triple of the WebAssembly release graph.
pub(crate) const WASM_TARGET: &str = "wasm32-unknown-unknown";

/// A parsed TOML document.
pub(crate) type TomlTable = BTreeMap<String, toml::Value>;

/// Edge kinds as Cargo reports them in `dep_kinds`.
pub(crate) const NORMAL: u8 = 1;
pub(crate) const BUILD: u8 = 2;
pub(crate) const DEV: u8 = 4;

/// One Cargo request. Requests that differ in any argument are different
/// inputs and are never substituted for each other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Request {
    /// `cargo metadata --locked --format-version 1 --manifest-path MANIFEST`,
    /// optionally with `--all-features` and `--filter-platform`.
    Metadata {
        manifest: String,
        all_features: bool,
        platform: Option<&'static str>,
    },
    /// `cargo metadata --no-deps --locked --format-version 1` at the root.
    NoDeps,
    /// `cargo -Z unstable-options SUBCOMMAND --workspace --locked --unit-graph`.
    UnitGraph(&'static str),
}

impl Request {
    fn arguments(&self, root: &Path) -> Vec<String> {
        let owned = |items: &[&str]| {
            items
                .iter()
                .map(|&item| item.to_owned())
                .collect::<Vec<_>>()
        };
        match self {
            Self::Metadata {
                manifest,
                all_features,
                platform,
            } => {
                let mut arguments = owned(&["metadata", "--locked", "--format-version", "1"]);
                arguments.push("--manifest-path".to_owned());
                arguments.push(root.join(manifest).display().to_string());
                if *all_features {
                    arguments.push("--all-features".to_owned());
                }
                if let Some(platform) = platform {
                    arguments.push("--filter-platform".to_owned());
                    arguments.push((*platform).to_owned());
                }
                arguments
            }
            Self::NoDeps => owned(&["metadata", "--no-deps", "--locked", "--format-version", "1"]),
            Self::UnitGraph(subcommand) => owned(&[
                "-Z",
                "unstable-options",
                subcommand,
                "--workspace",
                "--locked",
                "--unit-graph",
            ]),
        }
    }
}

impl fmt::Display for Request {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metadata {
                manifest,
                all_features,
                platform,
            } => {
                write!(output, "cargo metadata --locked --manifest-path {manifest}")?;
                if *all_features {
                    output.write_str(" --all-features")?;
                }
                if let Some(platform) = platform {
                    write!(output, " --filter-platform {platform}")?;
                }
                Ok(())
            }
            Self::NoDeps => output.write_str("cargo metadata --no-deps --locked"),
            Self::UnitGraph(subcommand) => write!(
                output,
                "cargo -Z unstable-options {subcommand} --workspace --locked --unit-graph"
            ),
        }
    }
}

/// Why evidence could not be acquired.
#[derive(Debug)]
pub(crate) enum Error {
    /// Cargo or git could not be started.
    Spawn { request: String, cause: io::Error },
    /// Cargo or git exited unsuccessfully.
    Failed {
        request: String,
        status: String,
        stderr: String,
    },
    /// A command wrote output that is not UTF-8.
    Utf8 { request: String },
    /// A command wrote output that is not JSON.
    Json { request: String, cause: json::Error },
    /// A JSON or TOML document lacks a field the policy reads, or holds it
    /// with the wrong type.
    Field {
        origin: String,
        field: String,
        expected: &'static str,
    },
    /// A committed file could not be read.
    Read { path: PathBuf, cause: io::Error },
    /// A file the policy regenerates could not be written.
    Write { path: PathBuf, cause: io::Error },
    /// A committed TOML file is malformed.
    Toml { path: String, cause: toml::Error },
    /// The fuzz workspace graph broke its isolation policy.
    Fuzz {
        lock: &'static str,
        cause: cargo_fuzz_policy::Error,
    },
    /// An evidence invariant failed; the message names the input.
    Invariant(String),
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { request, cause } => {
                write!(output, "`{request}` could not start: {cause}")
            }
            Self::Failed {
                request,
                status,
                stderr,
            } => {
                write!(
                    output,
                    "`{request}` failed with {status}:\n{}",
                    stderr.trim()
                )?;
                if request.contains("--unit-graph") {
                    output.write_str(
                        "\n\n`--unit-graph` is a nightly-only unstable option. This workspace pins a \
                         floating nightly in rust-toolchain.toml, so the gate has it; a shell that \
                         forces another toolchain through RUSTUP_TOOLCHAIN does not.",
                    )?;
                }
                Ok(())
            }
            Self::Utf8 { request } => write!(output, "`{request}` wrote output that is not UTF-8"),
            Self::Json { request, cause } => {
                write!(output, "`{request}` wrote output that is not JSON: {cause}")
            }
            Self::Field {
                origin,
                field,
                expected,
            } => write!(
                output,
                "{origin}: `{field}` is missing or is not {expected}; the policy reads it, so a \
                 schema change must be adopted in crates/helper-census/src/cargo_policy rather \
                 than guessed around"
            ),
            Self::Read { path, cause } => write!(output, "{}: {cause}", path.display()),
            Self::Write { path, cause } => {
                write!(output, "{}: cannot write: {cause}", path.display())
            }
            Self::Toml { path, cause } => write!(output, "{path}: {cause}"),
            Self::Fuzz { lock, cause } => write!(output, "{lock}: {cause}"),
            Self::Invariant(message) => output.write_str(message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { cause, .. } | Self::Read { cause, .. } | Self::Write { cause, .. } => {
                Some(cause)
            }
            Self::Json { cause, .. } => Some(cause),
            Self::Toml { cause, .. } => Some(cause),
            Self::Fuzz { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

impl StructuredError for Error {
    thin_rust_error::error_visit! {
        Spawn { request, cause } => "cargo-policy-spawn" {
            "request" => Text(request),
            "cause" => Cause(cause),
        },
        Failed { request, status, stderr } => "cargo-policy-command-failed" {
            "request" => Text(request),
            "status" => Text(status),
            "stderr" => Text(stderr),
        },
        Utf8 { request } => "cargo-policy-utf8" { "request" => Text(request) },
        Json { request, cause } => "cargo-policy-json" {
            "request" => Text(request),
            "cause" => Cause(cause),
        },
        Field { origin, field, expected } => "cargo-policy-field" {
            "origin" => Text(origin),
            "field" => Text(field),
            "expected" => Text(expected),
        },
        Read { path, cause } => "cargo-policy-read" {
            "path" => Bytes(path.as_os_str().as_encoded_bytes()),
            "cause" => Cause(cause),
        },
        Write { path, cause } => "cargo-policy-write" {
            "path" => Bytes(path.as_os_str().as_encoded_bytes()),
            "cause" => Cause(cause),
        },
        Toml { path, cause } => "cargo-policy-toml" {
            "path" => Text(path),
            "line" => Unsigned(cause.line as u128),
            "message" => Text(&cause.message),
        },
        Fuzz { lock, cause } => "cargo-policy-fuzz" {
            "lock" => Text(lock),
            "cause" => Cause(cause),
        },
        Invariant(message) => "cargo-policy-invariant" { "message" => Text(message) },
    }
}

fn field_error(origin: &str, field: impl Into<String>, expected: &'static str) -> Error {
    Error::Field {
        origin: origin.to_owned(),
        field: field.into(),
        expected,
    }
}

/// Read `name` of `value` as a string.
pub(crate) fn json_str<'a>(
    value: &'a Value,
    name: &str,
    origin: &str,
    at: &str,
) -> Result<&'a str, Error> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| field_error(origin, format!("{at}{name}"), "a string"))
}

/// Read `name` of `value` as an array.
pub(crate) fn json_array<'a>(
    value: &'a Value,
    name: &str,
    origin: &str,
    at: &str,
) -> Result<&'a [Value], Error> {
    value
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| field_error(origin, format!("{at}{name}"), "an array"))
}

/// Read `name` of `value` as a Boolean.
pub(crate) fn json_bool(value: &Value, name: &str, origin: &str, at: &str) -> Result<bool, Error> {
    value
        .get(name)
        .and_then(Value::as_bool)
        .ok_or_else(|| field_error(origin, format!("{at}{name}"), "a Boolean"))
}

/// Read `name` of `value`, failing when it is absent.
pub(crate) fn json_field<'a>(
    value: &'a Value,
    name: &str,
    origin: &str,
    at: &str,
) -> Result<&'a Value, Error> {
    value
        .as_object()
        .and_then(|object| object.get(name))
        .ok_or_else(|| field_error(origin, format!("{at}{name}"), "present"))
}

/// One package target.
#[derive(Debug)]
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) kinds: Vec<String>,
    pub(crate) test: bool,
    pub(crate) src_path: String,
}

/// One package of a metadata document.
#[derive(Debug)]
pub(crate) struct Package {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: Option<String>,
    /// `publish = false`, which Cargo reports as an empty registry list.
    pub(crate) unpublished: bool,
    pub(crate) targets: Vec<Target>,
}

/// One resolved dependency edge.
#[derive(Debug)]
pub(crate) struct Dep {
    pub(crate) pkg: String,
    /// [`NORMAL`], [`BUILD`] and [`DEV`] bits.
    pub(crate) kinds: u8,
}

/// One resolved node.
#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) id: String,
    pub(crate) deps: Vec<Dep>,
}

/// A `cargo metadata --format-version 1` document, read once into the
/// fields the policy uses. The original document is kept for the fuzz
/// isolation policy, which reads it directly.
#[derive(Debug)]
pub(crate) struct Metadata {
    pub(crate) workspace_members: Vec<String>,
    pub(crate) packages: Vec<Package>,
    /// `None` for a `--no-deps` document, whose `resolve` is `null`.
    pub(crate) resolve: Option<Vec<Node>>,
    pub(crate) raw: Value,
}

impl Metadata {
    /// Read the fields the policy uses, naming `origin` and the field on
    /// failure.
    pub(crate) fn parse(raw: Value, origin: &str) -> Result<Self, Error> {
        let mut workspace_members = Vec::new();
        for (index, member) in json_array(&raw, "workspace_members", origin, "")?
            .iter()
            .enumerate()
        {
            let id = member.as_str().ok_or_else(|| {
                field_error(origin, format!("workspace_members[{index}]"), "a string")
            })?;
            workspace_members.push(id.to_owned());
        }
        let mut packages = Vec::new();
        for (index, package) in json_array(&raw, "packages", origin, "")?.iter().enumerate() {
            let at = format!("packages[{index}].");
            let publish = json_field(package, "publish", origin, &at)?;
            let unpublished = match publish {
                Value::Null => false,
                Value::Array(registries) => registries.is_empty(),
                _ => {
                    return Err(field_error(
                        origin,
                        format!("{at}publish"),
                        "null or an array",
                    ));
                }
            };
            let source = match json_field(package, "source", origin, &at)? {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                _ => {
                    return Err(field_error(
                        origin,
                        format!("{at}source"),
                        "null or a string",
                    ));
                }
            };
            let mut targets = Vec::new();
            for (target_index, target) in json_array(package, "targets", origin, &at)?
                .iter()
                .enumerate()
            {
                let at = format!("{at}targets[{target_index}].");
                let kinds = json_array(target, "kind", origin, &at)?
                    .iter()
                    .map(|kind| {
                        kind.as_str().map(str::to_owned).ok_or_else(|| {
                            field_error(origin, format!("{at}kind"), "an array of strings")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                targets.push(Target {
                    name: json_str(target, "name", origin, &at)?.to_owned(),
                    kinds,
                    test: json_bool(target, "test", origin, &at)?,
                    src_path: json_str(target, "src_path", origin, &at)?.to_owned(),
                });
            }
            packages.push(Package {
                id: json_str(package, "id", origin, &at)?.to_owned(),
                name: json_str(package, "name", origin, &at)?.to_owned(),
                version: json_str(package, "version", origin, &at)?.to_owned(),
                source,
                unpublished,
                targets,
            });
        }
        let resolve = match json_field(&raw, "resolve", origin, "")? {
            Value::Null => None,
            resolve => {
                let mut nodes = Vec::new();
                for (index, node) in json_array(resolve, "nodes", origin, "resolve.")?
                    .iter()
                    .enumerate()
                {
                    let at = format!("resolve.nodes[{index}].");
                    let mut deps = Vec::new();
                    for (dep_index, dep) in
                        json_array(node, "deps", origin, &at)?.iter().enumerate()
                    {
                        let at = format!("{at}deps[{dep_index}].");
                        let mut kinds = 0;
                        for kind in json_array(dep, "dep_kinds", origin, &at)? {
                            kinds |= match json_field(
                                kind,
                                "kind",
                                origin,
                                &format!("{at}dep_kinds[]."),
                            )? {
                                Value::Null => NORMAL,
                                Value::String(text) if text == "build" => BUILD,
                                Value::String(text) if text == "dev" => DEV,
                                _ => {
                                    return Err(field_error(
                                        origin,
                                        format!("{at}dep_kinds[].kind"),
                                        "null, \"build\" or \"dev\"",
                                    ));
                                }
                            };
                        }
                        deps.push(Dep {
                            pkg: json_str(dep, "pkg", origin, &at)?.to_owned(),
                            kinds,
                        });
                    }
                    nodes.push(Node {
                        id: json_str(node, "id", origin, &at)?.to_owned(),
                        deps,
                    });
                }
                Some(nodes)
            }
        };
        Ok(Self {
            workspace_members,
            packages,
            resolve,
            raw,
        })
    }
}

/// How much work one invocation did to acquire its evidence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) cargo: usize,
    pub(crate) git: usize,
    pub(crate) json: usize,
    pub(crate) toml: usize,
    pub(crate) reads: usize,
}

impl fmt::Display for Counts {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "evidence: {} cargo invocations, {} git listings, {} JSON documents and {} TOML \
             documents parsed, {} files read",
            self.cargo, self.git, self.json, self.toml, self.reads
        )
    }
}

/// The per-invocation evidence owner.
pub(crate) struct Evidence {
    root: PathBuf,
    metadata: BTreeMap<Request, Rc<Metadata>>,
    unit_graphs: BTreeMap<&'static str, Rc<Value>>,
    texts: BTreeMap<String, Rc<str>>,
    tomls: BTreeMap<String, Rc<TomlTable>>,
    manifests: BTreeMap<String, Rc<TomlTable>>,
    tracked: Option<Rc<[String]>>,
    counts: Counts,
}

impl Evidence {
    /// Evidence for the checkout at `root`, which must exist.
    pub(crate) fn new(root: &Path) -> Result<Self, Error> {
        let root = root.canonicalize().map_err(|cause| Error::Read {
            path: root.to_owned(),
            cause,
        })?;
        Ok(Self {
            root,
            metadata: BTreeMap::new(),
            unit_graphs: BTreeMap::new(),
            texts: BTreeMap::new(),
            tomls: BTreeMap::new(),
            manifests: BTreeMap::new(),
            tracked: None,
            counts: Counts::default(),
        })
    }

    /// The canonical checkout root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The work done so far.
    pub(crate) const fn counts(&self) -> Counts {
        self.counts
    }

    fn run(&mut self, program: &str, arguments: &[String], request: &str) -> Result<String, Error> {
        if program == "cargo" {
            self.counts.cargo += 1;
        } else {
            self.counts.git += 1;
        }
        let output = Command::new(program)
            .args(arguments)
            .current_dir(&self.root)
            .output()
            .map_err(|cause| Error::Spawn {
                request: request.to_owned(),
                cause,
            })?;
        if !output.status.success() {
            return Err(Error::Failed {
                request: request.to_owned(),
                status: output.status.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        String::from_utf8(output.stdout).map_err(|_| Error::Utf8 {
            request: request.to_owned(),
        })
    }

    fn json(&mut self, request: &Request) -> Result<Value, Error> {
        let label = request.to_string();
        let text = self.run("cargo", &request.arguments(&self.root), &label)?;
        self.counts.json += 1;
        let limits = json::Limits {
            unique_members: true,
            ..json::Limits::DEFAULT
        };
        json::read_slice(text.as_bytes(), limits).map_err(|cause| Error::Json {
            request: label,
            cause,
        })
    }

    /// The metadata a request answers, run once per invocation.
    fn metadata_for(&mut self, request: Request) -> Result<Rc<Metadata>, Error> {
        if let Some(found) = self.metadata.get(&request) {
            return Ok(Rc::clone(found));
        }
        let raw = self.json(&request)?;
        let parsed = Rc::new(Metadata::parse(raw, &format!("`{request}`"))?);
        self.metadata.insert(request, Rc::clone(&parsed));
        Ok(parsed)
    }

    /// `cargo metadata --locked` for the workspace whose manifest is
    /// `manifest`, relative to the root.
    pub(crate) fn metadata(
        &mut self,
        manifest: &str,
        all_features: bool,
        platform: Option<&'static str>,
    ) -> Result<Rc<Metadata>, Error> {
        self.metadata_for(Request::Metadata {
            manifest: manifest.to_owned(),
            all_features,
            platform,
        })
    }

    /// `cargo metadata --no-deps --locked` for the root workspace.
    pub(crate) fn no_deps(&mut self) -> Result<Rc<Metadata>, Error> {
        self.metadata_for(Request::NoDeps)
    }

    /// The unit graph of `cargo SUBCOMMAND --workspace`, as Cargo wrote it.
    pub(crate) fn unit_graph(&mut self, subcommand: &'static str) -> Result<Rc<Value>, Error> {
        if let Some(found) = self.unit_graphs.get(subcommand) {
            return Ok(Rc::clone(found));
        }
        let graph = Rc::new(self.json(&Request::UnitGraph(subcommand))?);
        self.unit_graphs.insert(subcommand, Rc::clone(&graph));
        Ok(graph)
    }

    /// A committed text file, read once.
    pub(crate) fn text(&mut self, relative: &str) -> Result<Rc<str>, Error> {
        if let Some(found) = self.texts.get(relative) {
            return Ok(Rc::clone(found));
        }
        let text: Rc<str> = self.fresh_text(relative)?.into();
        self.texts.insert(relative.to_owned(), Rc::clone(&text));
        Ok(text)
    }

    /// A file read now, bypassing the invocation's copy: for proving a file
    /// did not change while it was being validated.
    pub(crate) fn fresh_text(&mut self, relative: &str) -> Result<String, Error> {
        self.counts.reads += 1;
        let path = self.root.join(relative);
        std::fs::read_to_string(&path).map_err(|cause| Error::Read { path, cause })
    }

    /// A committed TOML file, parsed once.
    pub(crate) fn toml(&mut self, relative: &str) -> Result<Rc<TomlTable>, Error> {
        if let Some(found) = self.tomls.get(relative) {
            return Ok(Rc::clone(found));
        }
        let text = self.text(relative)?;
        self.counts.toml += 1;
        let table = Rc::new(toml::parse(&text).map_err(|cause| Error::Toml {
            path: relative.to_owned(),
            cause,
        })?);
        self.tomls.insert(relative.to_owned(), Rc::clone(&table));
        Ok(table)
    }

    /// A committed Cargo manifest, parsed once. Values of types the checks
    /// never read (floats, dates) are kept as text instead of refused.
    pub(crate) fn manifest(&mut self, relative: &str) -> Result<Rc<TomlTable>, Error> {
        if let Some(found) = self.manifests.get(relative) {
            return Ok(Rc::clone(found));
        }
        let text = self.text(relative)?;
        self.counts.toml += 1;
        let table = Rc::new(toml::parse_manifest(&text).map_err(|cause| Error::Toml {
            path: relative.to_owned(),
            cause,
        })?);
        self.manifests
            .insert(relative.to_owned(), Rc::clone(&table));
        Ok(table)
    }

    /// Every git-tracked path, from one `git ls-files -z`.
    ///
    /// "Committed" is the property the dependency gate holds reviewers to,
    /// and git is the only authority on it, so an unusable git is an error
    /// and never a narrower scan.
    pub(crate) fn tracked(&mut self) -> Result<Rc<[String]>, Error> {
        if let Some(found) = &self.tracked {
            return Ok(Rc::clone(found));
        }
        let root = self.root.display().to_string();
        let listing = self.run(
            "git",
            &[
                "-C".to_owned(),
                root.clone(),
                "ls-files".to_owned(),
                "-z".to_owned(),
            ],
            &format!(
                "git -C {root} ls-files -z (finding every committed Cargo.lock and Cargo.toml)"
            ),
        )?;
        let paths: Rc<[String]> = listing
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        self.tracked = Some(Rc::clone(&paths));
        Ok(paths)
    }
}

/// The paths in a listing whose final component is exactly `basename`,
/// sorted. Near misses such as `Cargo.lock.bak` are not the file.
pub(crate) fn with_basename<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    basename: &str,
) -> Vec<String> {
    let mut found: Vec<String> = paths
        .into_iter()
        .filter(|path| !path.is_empty() && path.rsplit('/').next() == Some(basename))
        .map(str::to_owned)
        .collect();
    found.sort();
    found
}
