// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Stage a preflighted extraction, then either publish without replacement
//! or enter the exchange protocol under a separate grant.

use super::{
    ALGORITHM, Custody, DirectoryId, ExchangePlan, File, LinuxExchange, changed, component,
    construct, id, io, walk,
};
use purrdf::gts::v2::{
    extraction::Plan,
    publication::{Publication, ReplacementGrant, TreePin, publish},
};
use std::fmt;

/// One immutable host request. Keep the plan for its complete path mapping.
#[derive(Debug)]
pub struct Extraction<'a> {
    plan: &'a Plan<'a>,
    destination: &'a str,
    private: [u8; 32],
    used: std::cell::Cell<bool>,
}

/// A construction refusal. No exchange or fresh rename was acknowledged.
#[derive(Debug)]
pub struct Failure {
    /// Whether this request created a private directory. Retain it for inspection.
    pub staged: bool,
    /// The failed host operation.
    pub cause: io::Error,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PF-files extraction failed ({}, staging created = {})",
            self.cause, self.staged
        )
    }
}
impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl thin_rust_error::StructuredError for Failure {
    thin_rust_error::error_visit! {
        @record self { staged, cause } => "files-host-staging" {
            "staged" => Boolean(self.staged),
            "cause" => Cause(&self.cause),
        }
    }
}

/// Host disposition for one request. No variant removes any tree.
#[derive(Debug)]
#[must_use]
#[expect(
    clippy::large_enum_variant,
    reason = "return every retained handle and observation without allocating after exchange"
)]
pub enum Outcome<'a, C> {
    /// A fresh atomic rename and parent synchronization both succeeded.
    Fresh {
        /// Pinned destination parent.
        parent: DirectoryId,
        /// The staged identity and planned digest, proved at destination.
        destination: TreePin,
    },
    /// Fresh rename or durability could not be confirmed. Retain both handles.
    Unconfirmed {
        /// Parent handle.
        parent: File,
        /// Staged handle.
        staged: File,
        /// Exclusive custody.
        custody: C,
        /// Failed operation.
        error: io::Error,
    },
    /// Full replacement outcome including pins for both orientations.
    Replacement(ExchangePlan<'a>, Publication<'a, LinuxExchange<C>>),
}

impl<'a> Extraction<'a> {
    /// Prepare a single-component destination and a random private name.
    /// Call before opening the destination parent.
    ///
    /// # Errors
    /// Refuse an invalid component, unavailable OS entropy or an unsupported
    /// root mode that would expose a private tree before publication.
    pub fn new(plan: &'a Plan<'a>, destination: &'a str) -> io::Result<Self> {
        component(destination)?;
        if destination.contains('\\') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for entry in plan.entries() {
            construct::modified(entry.metadata)?;
            if let purrdf::gts::v2::extraction::Object::SymbolicLink(target) = entry.object
                && target.len() >= libc::PATH_MAX as usize
            {
                return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
            // Verification must be able to reopen this tree after a restart.
            let required = if entry.object == purrdf::gts::v2::extraction::Object::Directory {
                0o500
            } else {
                0o400
            };
            if entry
                .metadata
                .mode
                .is_some_and(|mode| mode & required != required)
            {
                return Err(io::ErrorKind::Unsupported.into());
            }
            if entry.path.is_empty() && entry.metadata.mode.is_some_and(|mode| mode & 0o077 != 0) {
                return Err(io::ErrorKind::Unsupported.into());
            }
        }
        let mut random = [0u8; 16];
        // SAFETY: The OS fills at most the writable extent of the local array.
        let size = unsafe {
            libc::syscall(
                libc::SYS_getrandom,
                random.as_mut_ptr(),
                random.len(),
                0_u32,
            )
        };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size != 16 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut private = [0; 32];
        let name =
            purrdf_hash::hex::encode_to_slice(&random, &mut private).map_err(io::Error::other)?;
        if name == destination {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(Self {
            plan,
            destination,
            private,
            used: std::cell::Cell::new(false),
        })
    }

    /// Random single component reserved for this attempt.
    #[must_use]
    pub fn staging(&self) -> &str {
        std::str::from_utf8(&self.private)
            .expect("the private name contains only hexadecimal digits")
    }

    /// Mapping and complete path correspondence for this request.
    #[must_use]
    pub const fn plan(&self) -> &Plan<'a> {
        self.plan
    }

    /// Execute against a fresh destination by default. A replacement requires
    /// a matching independent grant before creating anything. Retain the
    /// request and its path mapping alongside the returned evidence.
    ///
    /// # Errors
    /// Returns a refusal with staging status for any failed precondition or
    /// construction step. Uncertain publication keeps the live handles.
    pub fn run<C: Custody>(
        &self,
        parent: File,
        custody: C,
        grant: Option<ReplacementGrant<'_>>,
    ) -> Result<Outcome<'_, C>, Failure> {
        let mut staged = false;
        self.attempt(parent, custody, grant, &mut staged)
            .map_err(|cause| Failure { staged, cause })
    }

    fn attempt<C: Custody>(
        &self,
        parent: File,
        custody: C,
        grant: Option<ReplacementGrant<'_>>,
        created: &mut bool,
    ) -> io::Result<Outcome<'_, C>> {
        let destination = self.destination;
        let staging = self.staging();
        let parent_id = id(&parent)?;
        let check = || walk::guard(&parent, parent_id, &|| custody.check(&parent));
        check()?;
        custody.support(&parent, grant.is_some())?;
        check()?;
        let old = if let Some(grant) = grant {
            if grant.parent != parent_id
                || grant.destination != destination
                || grant.algorithm != ALGORITHM
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let original = walk::directory(&parent, destination)?;
            if walk::measure(&original, &check)? != grant.original {
                return Err(changed());
            }
            Some((original, grant.original))
        } else {
            absent(&parent, destination)?;
            None
        };
        check()?;
        if self.used.replace(true) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        construct::mkdir(&parent, staging)?;
        *created = true;
        check()?;
        let root = walk::directory(&parent, staging)?;
        let planned = TreePin {
            root: id(&root)?,
            digest: self.plan.digest(),
        };
        let fenced = || {
            check()?;
            if id(&walk::directory(&parent, staging)?)? != planned.root {
                return Err(changed());
            }
            Ok(())
        };
        construct::build(&root, self.plan, &fenced)?;
        fenced()?;
        parent.sync_all()?;
        if let Some((handle, original)) = old {
            let plan = ExchangePlan {
                parent: parent_id,
                destination,
                staging,
                algorithm: ALGORITHM,
                original,
                planned,
            };
            let host = LinuxExchange::new(parent, handle, root, custody);
            return Ok(Outcome::Replacement(plan, publish(host, plan, grant)));
        }
        if walk::measure(&root, &fenced)? != planned {
            return Err(changed());
        }
        fenced()?;
        absent(&parent, destination)?;
        fenced()?;
        let result = construct::no_replace(&parent, staging, destination);
        if let Err(e) = &result
            && e.kind() == io::ErrorKind::AlreadyExists
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let verified = result.and_then(|()| {
            check()?;
            parent.sync_all()?;
            if walk::inspect(&parent, destination, &custody)? != planned {
                return Err(changed());
            }
            Ok(())
        });
        Ok(match verified {
            Ok(()) => Outcome::Fresh {
                parent: parent_id,
                destination: planned,
            },
            Err(error) => Outcome::Unconfirmed {
                parent,
                staged: root,
                custody,
                error,
            },
        })
    }
}

fn absent(parent: &File, name: &str) -> io::Result<()> {
    let present = match walk::child(parent, name, libc::O_PATH, 0) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    purrdf::gts::v2::publication::require_fresh(present, true)
}
