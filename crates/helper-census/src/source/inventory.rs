// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Every enumeration and read retains its path and cause. Only the initial
//! lookup of a conventional, optional path may report absence.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Debug)]
pub(crate) enum Discovery {
    Io {
        operation: &'static str,
        path: PathBuf,
        cause: io::Error,
    },
    Lex {
        path: String,
        cause: proc_macro2::LexError,
    },
    Syntax {
        path: String,
        cause: syn::Error,
    },
    Manifest {
        path: String,
        cause: crate::toml::Error,
    },
    Invalid {
        path: String,
        message: String,
    },
}

impl fmt::Display for Discovery {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                cause,
            } => write!(out, "{operation} {}: {cause}", path.display()),
            Self::Lex { path, cause } => write!(out, "tokenize {path}: {cause}"),
            Self::Syntax { path, cause } => write!(out, "parse {path}: {cause}"),
            Self::Manifest { path, cause } => write!(out, "parse {path}: {cause}"),
            Self::Invalid { path, message } => write!(out, "{path}: {message}"),
        }
    }
}

impl std::error::Error for Discovery {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { cause, .. } => Some(cause),
            Self::Lex { cause, .. } => Some(cause),
            Self::Syntax { cause, .. } => Some(cause),
            Self::Manifest { cause, .. } => Some(cause),
            Self::Invalid { .. } => None,
        }
    }
}

fn io_error(operation: &'static str, path: &Path, cause: io::Error) -> Discovery {
    Discovery::Io {
        operation,
        path: path.to_owned(),
        cause,
    }
}

type Entries = Vec<(String, bool)>;

pub(crate) trait Tree {
    fn read(&self, path: &str) -> Result<String, Discovery>;
    fn list(&self, path: &str) -> Result<Entries, Discovery>;

    fn read_source(&self, path: &str) -> Result<String, Discovery> {
        self.read(path)
    }

    fn optional(&self, path: &str) -> Result<Option<String>, Discovery> {
        match self.read_source(path) {
            Err(Discovery::Io { cause, .. }) if cause.kind() == io::ErrorKind::NotFound => Ok(None),
            other => other.map(Some),
        }
    }
    fn optional_directory(&self, path: &str) -> Result<Entries, Discovery> {
        match self.list(path) {
            Err(Discovery::Io {
                operation: "list",
                cause,
                ..
            }) if cause.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            other => other,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Disk {
    pub(crate) root: PathBuf,
}

impl Tree for Disk {
    fn read_source(&self, path: &str) -> Result<String, Discovery> {
        let full = self.root.join(path);
        let metadata = std::fs::symlink_metadata(&full)
            .map_err(|cause| io_error("inspect source", &full, cause))?;
        if metadata.is_symlink() {
            return Err(Discovery::Invalid {
                path: full.display().to_string(),
                message: "cannot establish a unique source or manifest through a symbolic link"
                    .into(),
            });
        }
        self.read(path)
    }
    fn read(&self, path: &str) -> Result<String, Discovery> {
        let full = self.root.join(path);
        std::fs::read_to_string(&full).map_err(|cause| io_error("read", &full, cause))
    }

    fn list(&self, path: &str) -> Result<Entries, Discovery> {
        let directory = self.root.join(path);
        let entries =
            std::fs::read_dir(&directory).map_err(|cause| io_error("list", &directory, cause))?;
        let mut listed = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|cause| io_error("read entry in", &directory, cause))?;
            let name = entry.file_name().into_string().map_err(|_| {
                io_error(
                    "decode name",
                    &entry.path(),
                    io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 file name"),
                )
            })?;
            let kind = entry
                .file_type()
                .map_err(|cause| io_error("read file type", &entry.path(), cause))?;
            if name == "target"
                && (directory
                    .join("Cargo.toml")
                    .try_exists()
                    .map_err(|cause| io_error("check build root", &directory, cause))?
                    || (kind.is_symlink()
                        && matches!(path, "crates/geo/determinism" | "crates/hnsw/determinism")))
            {
                continue;
            }
            if kind.is_symlink()
                && matches!(path.split('/').next(), Some("crates" | "bindings"))
                && std::fs::metadata(entry.path())
                    .map_err(|cause| io_error("resolve link", &entry.path(), cause))?
                    .is_dir()
            {
                return Err(Discovery::Invalid {
                    path: entry.path().display().to_string(),
                    message:
                        "cannot establish a complete package inventory through a linked directory"
                            .to_owned(),
                });
            }
            listed.push((name, kind.is_dir()));
        }
        listed.sort();
        Ok(listed)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Memory {
    pub(crate) files: BTreeMap<String, String>,
}

impl Tree for Memory {
    fn read(&self, path: &str) -> Result<String, Discovery> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io_error("read", Path::new(path), io::ErrorKind::NotFound.into()))
    }

    fn list(&self, path: &str) -> Result<Entries, Discovery> {
        if self.files.contains_key(path) {
            return Err(io_error(
                "list",
                Path::new(path),
                io::ErrorKind::NotADirectory.into(),
            ));
        }
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut listed = BTreeSet::new();
        for file in self.files.keys() {
            if let Some(rest) = file.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    Some((directory, _)) => listed.insert((directory.to_owned(), true)),
                    None => listed.insert((rest.to_owned(), false)),
                };
            }
        }
        Ok(listed.into_iter().collect())
    }
}

pub(crate) struct Source {
    pub text: String,
    pub syntax: syn::File,
}

/// A successful acquisition consumes one Rust source and parses it once.
#[derive(Default, Debug)]
pub(crate) struct Counts {
    pub(crate) reads: usize,
    pub(crate) parses: usize,
}

impl Counts {
    pub(crate) fn parse(&mut self, path: &str, text: String) -> Result<Source, Discovery> {
        self.reads += 1;
        let syntax = syn::parse_file(&text).map_err(|cause| Discovery::Syntax {
            path: path.to_owned(),
            cause,
        })?;
        self.parses += 1;
        Ok(Source { text, syntax })
    }
}

/// The package owns syntax only until its targets have been walked. A
/// recursive module walk pins just the active files while adding a hidden
/// or explicitly named source to the same cache.
#[derive(Default)]
pub(super) struct Inventory {
    files: BTreeMap<String, Rc<Source>>,
    absent: BTreeSet<String>,
    pub(super) counts: Counts,
}

impl Inventory {
    pub(super) fn collect(
        &mut self,
        tree: &dyn Tree,
        directory: &str,
        entries: Entries,
    ) -> Result<(), Discovery> {
        for (name, is_dir) in entries {
            let path = format!("{directory}/{name}");
            if is_dir {
                if !name.starts_with('.') {
                    self.collect(tree, &path, tree.list(&path)?)?;
                }
            } else if Path::new(&name).extension().is_some_and(|ext| ext == "rs") {
                self.load(tree, &path)?;
            }
        }
        Ok(())
    }
    pub(super) fn files(&self) -> impl Iterator<Item = (&str, &Source)> {
        self.files
            .iter()
            .map(|(name, file)| (name.as_str(), file.as_ref()))
    }
    pub(super) fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    pub(super) fn load(&mut self, tree: &dyn Tree, path: &str) -> Result<Rc<Source>, Discovery> {
        if let Some(source) = self.files.get(path) {
            return Ok(source.clone());
        }
        self.insert(path, tree.read_source(path)?)
    }
    pub(super) fn available(&mut self, tree: &dyn Tree, path: &str) -> Result<bool, Discovery> {
        if self.contains(path) {
            return Ok(true);
        }
        if self.absent.contains(path) {
            return Ok(false);
        }
        let Some(text) = tree.optional(path)? else {
            self.absent.insert(path.into());
            return Ok(false);
        };
        self.insert(path, text)?;
        Ok(true)
    }
    fn insert(&mut self, path: &str, text: String) -> Result<Rc<Source>, Discovery> {
        let source = Rc::new(self.counts.parse(path, text)?);
        self.files.insert(path.to_owned(), source.clone());
        Ok(source)
    }
}
