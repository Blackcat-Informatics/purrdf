// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Atomic PF-files replacement under exclusive custody of a Linux directory.

use purrdf::gts::v2::extraction::ALGORITHM;
use purrdf::gts::v2::publication::{
    DirectoryId, ExchangeHost, ExchangePlan, ExchangeReply, Observations, ObservedTree, Orientation,
};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
mod walk;
pub use walk::inspect;
mod construct;
mod staging;
pub use staging::{Extraction, Failure, Outcome};

#[cfg(test)]
mod tests;

/// Host authority for one protected parent and both complete directory trees.
/// Exclusive custody must span observation, exchange and synchronization.
/// A system unable to exclude uncooperative writers cannot implement this
/// contract with an advisory lock alone.
pub trait Custody {
    /// Reject hosts that lack the specified atomic rename operation,
    /// durable synchronization or exclusive private construction.
    ///
    /// # Errors
    /// Report unsupported guarantees before creating a staging directory.
    fn support(&self, parent: &File, replacement: bool) -> io::Result<()>;

    /// Verify exclusive control of the pinned parent and both trees.
    ///
    /// # Errors
    /// Refuse a lost fence or an unsupported locking discipline.
    fn check(&self, parent: &File) -> io::Result<()>;

    /// Persist the recovery record outside the trees before publication,
    /// or verify the existing durable record when reopening for recovery.
    ///
    /// # Errors
    /// Refuse a changed plan or unsupported digest algorithm. Report any
    /// journal or synchronization failure.
    fn journal(&mut self, plan: ExchangePlan<'_>, reopening: bool) -> io::Result<()>;
}

/// A pinned directory pair. Neither name is removed on drop.
#[derive(Debug)]
pub struct LinuxExchange<C> {
    parent: File,
    original: Option<File>,
    staged: Option<File>,
    custody: C,
}

fn id(directory: &File) -> io::Result<DirectoryId> {
    let metadata = directory.metadata()?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(DirectoryId {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "PF-files directory identity changed",
    )
}

struct Component([u8; 256]);

impl Component {
    const fn as_ptr(&self) -> *const libc::c_char {
        self.0.as_ptr().cast()
    }

    fn rename_in(&self, parent: &File, to: &Self, flags: libc::c_uint) -> io::Result<()> {
        let fd = parent.as_raw_fd();
        // SAFETY: The directory and both terminated component names remain
        // live for the call. Use the kernel ABI on Linux libcs without a wrapper.
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                fd,
                self.as_ptr(),
                fd,
                to.as_ptr(),
                flags,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn component(name: &str) -> io::Result<Component> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if name.len() > 255 {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    let mut bytes = [0; 256];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    Ok(Component(bytes))
}

impl<C: Custody> LinuxExchange<C> {
    /// Take the directory handles pinned at preflight and private construction.
    /// Open the parent for directory synchronization. Keep custody until an
    /// explicit decision about the displaced tree.
    #[must_use]
    const fn new(parent: File, original: File, staged: File, custody: C) -> Self {
        Self {
            parent,
            original: Some(original),
            staged: Some(staged),
            custody,
        }
    }

    /// Retain an interrupted journal under the pinned parent. Authorized
    /// recovery verifies the journal before opening either name and pins
    /// both roots by identity, regardless of their current orientation.
    #[must_use]
    pub fn resume(
        parent: File,
        custody: C,
        plan: ExchangePlan<'_>,
    ) -> purrdf::gts::v2::publication::Replacement<'_, Self> {
        let host = Self {
            parent,
            original: None,
            staged: None,
            custody,
        };
        purrdf::gts::v2::publication::Replacement::interrupted(host, plan)
    }

    /// Release the verified parent, original, staged and custody handles to
    /// the caller for an explicit disposition. An unsettled replacement
    /// retains the host and cannot release it.
    #[must_use]
    pub fn into_parts(self) -> (File, Option<File>, Option<File>, C) {
        (self.parent, self.original, self.staged, self.custody)
    }

    fn guard(&self, plan: ExchangePlan<'_>) -> io::Result<()> {
        self.custody.check(&self.parent)?;
        if plan.algorithm != ALGORITHM
            || id(&self.parent)? != plan.parent
            || self
                .original
                .as_ref()
                .map(id)
                .transpose()?
                .is_some_and(|p| p != plan.original.root)
            || self
                .staged
                .as_ref()
                .map(id)
                .transpose()?
                .is_some_and(|p| p != plan.planned.root)
        {
            return Err(changed());
        }
        Ok(())
    }

    fn open(&self, plan: ExchangePlan<'_>, name: &str) -> io::Result<File> {
        self.guard(plan)?;
        walk::directory(&self.parent, name)
    }

    fn observe_name(&mut self, plan: ExchangePlan<'_>, name: &str) -> io::Result<ObservedTree> {
        component(name)?;
        let dir = self.open(plan, name)?;
        let root = id(&dir)?;
        let digest = if root == plan.original.root || root == plan.planned.root {
            let result = walk::measure(&dir, &|| self.guard(plan)).map(|pin| pin.digest);
            if root == plan.original.root {
                self.original.get_or_insert(dir);
            } else {
                self.staged.get_or_insert(dir);
            }
            result
        } else {
            Err(changed())
        };
        let recheck = self.open(plan, name).and_then(|dir| id(&dir));
        Ok(ObservedTree {
            root,
            digest,
            recheck,
        })
    }

    fn swap(&self, plan: ExchangePlan<'_>, before: Orientation) -> io::Result<ExchangeReply> {
        let left = component(plan.destination)?;
        let right = component(plan.staging)?;
        let expected = match before {
            Orientation::Original => (plan.original.root, plan.planned.root),
            Orientation::Replaced => (plan.planned.root, plan.original.root),
        };
        let destination = self.open(plan, plan.destination)?;
        let staging = self.open(plan, plan.staging)?;
        if (id(&destination)?, id(&staging)?) != expected {
            return Err(changed());
        }
        self.guard(plan)?;
        if let Err(error) = left.rename_in(&self.parent, &right, libc::RENAME_EXCHANGE) {
            return Ok(ExchangeReply::Unknown(error));
        }
        Ok(
            match self.guard(plan).and_then(|()| self.parent.sync_all()) {
                Ok(()) => ExchangeReply::Completed,
                Err(error) => ExchangeReply::Unknown(error),
            },
        )
    }
}

impl<C: Custody> ExchangeHost for LinuxExchange<C> {
    fn prepare(&mut self, plan: ExchangePlan<'_>) -> io::Result<()> {
        component(plan.destination)?;
        component(plan.staging)?;
        self.guard(plan)?;
        self.custody.support(&self.parent, true)?;
        self.custody.journal(plan, false)?;
        self.guard(plan)?;
        self.parent.sync_all()
    }

    fn observe(&mut self, plan: ExchangePlan<'_>) -> Observations {
        Observations {
            destination: self.observe_name(plan, plan.destination),
            staging: self.observe_name(plan, plan.staging),
        }
    }

    fn exchange(
        &mut self,
        permit: purrdf::gts::v2::publication::ExchangePermit<'_>,
    ) -> ExchangeReply {
        let (plan, before) = permit.into_parts();
        self.swap(plan, before)
            .unwrap_or_else(ExchangeReply::Unchanged)
    }

    fn recover(&mut self, plan: ExchangePlan<'_>) -> io::Result<()> {
        self.guard(plan)?;
        self.custody.support(&self.parent, true)?;
        self.custody.journal(plan, true)?;
        self.guard(plan)?;
        self.parent.sync_all()
    }
}
