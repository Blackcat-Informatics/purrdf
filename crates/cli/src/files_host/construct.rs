// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Construct only beneath the exclusive staging handle.

use super::{
    DirectoryId, File, changed, component, id, io,
    walk::{child, directory, guard, inode},
};
use purrdf::gts::v2::extraction::{Entry, Metadata, Object, Operation, Plan};
use std::io::Write as _;
use std::os::{
    fd::AsRawFd as _,
    unix::fs::{MetadataExt as _, PermissionsExt as _},
};

pub(super) fn syscall(status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn mkdir(parent: &File, name: &str) -> io::Result<()> {
    let name = component(name)?;
    // SAFETY: A pinned parent, terminated component and private initial mode.
    syscall(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) })
}

pub(super) fn no_replace(parent: &File, from: &str, to: &str) -> io::Result<()> {
    let from = component(from)?;
    let to = component(to)?;
    let fd = parent.as_raw_fd();
    // SAFETY: Each component is terminated and the directory is live.
    syscall(unsafe { libc::renameat2(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_NOREPLACE) })
}

// Both fields depend on the Linux ABI, including the width of time_t.
fn time_field<T: TryFrom<i64>>(value: i64) -> io::Result<T>
where
    T::Error: std::error::Error + Send + Sync + 'static,
{
    T::try_from(value).map_err(io::Error::other)
}

fn timestamp(seconds: i64, nanos: impl Into<i64>) -> io::Result<libc::timespec> {
    // SAFETY: Linux timespec contains two integer fields and, on some
    // 32-bit ABIs, private padding. All fields admit all-zero bits.
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    time.tv_sec = time_field(seconds)?;
    time.tv_nsec = time_field(nanos.into())?;
    Ok(time)
}

pub(super) fn modified(meta: Metadata) -> io::Result<libc::timespec> {
    let (seconds, nanos) = meta.modified.unwrap_or_default();
    timestamp(seconds, nanos)
}

fn apply(file: &File, meta: Metadata, default_mode: u32) -> io::Result<()> {
    let times = [timestamp(0, libc::UTIME_OMIT)?, modified(meta)?];
    file.set_permissions(std::fs::Permissions::from_mode(
        meta.mode.unwrap_or(default_mode),
    ))?;
    // SAFETY: The descriptor pins the created object and two valid timestamps
    // remain live throughout the call.
    syscall(unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) })?;
    file.sync_all()
}

struct Created {
    file: File,
    identity: (u64, u64),
    links: u64,
}

impl Created {
    fn new(file: File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            file,
            identity: inode(&meta),
            links: meta.nlink(),
        })
    }

    fn directory(&self, check: &impl Fn() -> io::Result<()>) -> io::Result<&File> {
        guard(
            &self.file,
            DirectoryId {
                device: self.identity.0,
                inode: self.identity.1,
            },
            check,
        )?;
        Ok(&self.file)
    }

    fn verify(&self, file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() || inode(&meta) != self.identity || meta.nlink() != self.links {
            return Err(changed());
        }
        Ok(())
    }
}

struct Objects<'a> {
    root: &'a File,
    root_id: DirectoryId,
    entries: &'a [Entry<'a>],
    created: Vec<Option<Created>>,
}

impl Objects<'_> {
    fn get(&self, i: usize) -> io::Result<&Created> {
        self.created
            .get(i)
            .and_then(Option::as_ref)
            .ok_or_else(changed)
    }

    fn parent(&self, i: usize, check: &impl Fn() -> io::Result<()>) -> io::Result<(&File, &str)> {
        let (name, path) = self.entries[i].path.split_last().ok_or_else(changed)?;
        let dir = if path.is_empty() {
            guard(self.root, self.root_id, check)?;
            self.root
        } else {
            let index = self
                .entries
                .binary_search_by(|entry| entry.path.as_slice().cmp(path))
                .map_err(|_| changed())?;
            self.get(index)?.directory(check)?
        };
        Ok((dir, name))
    }

    fn link(
        &mut self,
        i: usize,
        source: usize,
        check: &impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let (dir, from) = self.parent(source, check)?;
        let pinned = self.get(source)?;
        let current = child(dir, from, libc::O_PATH, 0)?;
        pinned.verify(&current)?;
        let from = component(from)?;
        let (parent, name) = self.parent(i, check)?;
        let to = component(name)?;
        // SAFETY: Both descriptors are pinned. Neither component contains
        // a slash. A zero flag forbids dereferencing a symbolic source.
        syscall(unsafe {
            libc::linkat(
                dir.as_raw_fd(),
                from.as_ptr(),
                parent.as_raw_fd(),
                to.as_ptr(),
                0,
            )
        })?;
        let (parent, name) = self.parent(i, check)?;
        let linked = child(parent, name, libc::O_PATH, 0)?;
        let pinned = self.created[source].as_mut().ok_or_else(changed)?;
        pinned.links = pinned.links.checked_add(1).ok_or_else(changed)?;
        pinned.verify(&current)?;
        pinned.verify(&linked)
    }

    fn create(&mut self, i: usize, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
        let (parent, name) = self.parent(i, check)?;
        let object = match self.entries[i].object {
            Object::Directory => {
                mkdir(parent, name)?;
                let (parent, name) = self.parent(i, check)?;
                Created::new(directory(parent, name)?)?
            }
            Object::Regular(bytes) => {
                const TEMP: &str = ".gts2-control";
                let mut file = child(
                    parent,
                    TEMP,
                    libc::O_CREAT | libc::O_WRONLY | libc::O_EXCL,
                    0o600,
                )?;
                file.write_all(bytes)?;
                file.sync_all()?;
                let object = Created::new(file)?;
                if object.links != 1 {
                    return Err(changed());
                }
                let (parent, name) = self.parent(i, check)?;
                no_replace(parent, TEMP, name)?;
                let (parent, name) = self.parent(i, check)?;
                object.verify(&child(parent, name, libc::O_PATH, 0)?)?;
                object
            }
            Object::HardLink(source) => return self.link(i, source, check),
            Object::SymbolicLink(target) => {
                let mut buffer = [0; libc::PATH_MAX as usize];
                let extent = buffer
                    .get_mut(..=target.len())
                    .ok_or(io::ErrorKind::InvalidInput)?;
                extent[..target.len()].copy_from_slice(target.as_bytes());
                let target =
                    std::ffi::CStr::from_bytes_with_nul(extent).map_err(io::Error::other)?;
                let name = component(name)?;
                // SAFETY: Both strings are terminated and symlinkat stores
                // the target without resolving it.
                return syscall(unsafe {
                    libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr())
                });
            }
        };
        self.created[i] = Some(object);
        Ok(())
    }

    fn metadata(&self, i: usize, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
        let entry = &self.entries[i];
        if entry.path.is_empty() || matches!(entry.object, Object::SymbolicLink(_)) {
            return Ok(());
        }
        let (parent, name) = self.parent(i, check)?;
        let pin = self.get(i)?;
        let current = child(parent, name, libc::O_PATH, 0)?;
        if entry.object == Object::Directory {
            if inode(&current.metadata()?) != pin.identity {
                return Err(changed());
            }
            apply(pin.directory(check)?, entry.metadata, 0o700)
        } else {
            pin.verify(&current)?;
            apply(&pin.file, entry.metadata, 0o600)
        }
    }
}

pub(super) fn build(
    root: &File,
    plan: &Plan<'_>,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let entries = plan.entries();
    let mut created = Vec::new();
    created
        .try_reserve_exact(entries.len())
        .map_err(io::Error::other)?;
    created.resize_with(entries.len(), || None);
    let mut objects = Objects {
        root,
        root_id: id(root)?,
        entries,
        created,
    };
    for &step in plan.operations() {
        match step {
            Operation::Create(i) => objects.create(i, check)?,
            Operation::Metadata(i) => objects.metadata(i, check)?,
        }
    }
    let meta = entries
        .first()
        .filter(|e| e.path.is_empty())
        .map_or_else(Metadata::default, |entry| entry.metadata);
    guard(root, objects.root_id, check)?;
    apply(root, meta, 0o700)
}
