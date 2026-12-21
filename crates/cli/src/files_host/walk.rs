// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Digest a complete tree independently of the plan, including unexpected entries.

use super::{Custody, DirectoryId, File, changed, id, io};
use crate::glob_host::{Cursor, open_at, open_directory};
use purrdf::glob::filesystem::{Directory as _, EntryKind};
use purrdf::gts::v2::{
    extraction::{Metadata, TreeDigest},
    publication::TreePin,
};
use purrdf_core::FastMap;
use purrdf_hash::blake3;
use std::os::{fd::AsRawFd as _, unix::fs::MetadataExt as _};

const BENEATH: u64 = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;

pub(super) fn directory(parent: &File, name: &str) -> io::Result<File> {
    open_directory(
        parent.as_raw_fd(),
        name.as_bytes(),
        libc::O_RDONLY | libc::O_NOFOLLOW,
        BENEATH,
    )
    .map(File::from)
}

pub(super) fn child(parent: &File, name: &str, flags: i32, mode: u64) -> io::Result<File> {
    open_at(
        parent.as_raw_fd(),
        name.as_bytes(),
        flags | libc::O_NOFOLLOW,
        mode,
        BENEATH,
    )
    .map(File::from)
}

pub(super) fn inode(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn attributes(meta: &std::fs::Metadata) -> io::Result<Metadata> {
    Ok(Metadata {
        mode: Some(meta.mode() & 0o7777),
        modified: Some((
            meta.mtime(),
            u32::try_from(meta.mtime_nsec()).map_err(io::Error::other)?,
        )),
    })
}

struct Level {
    dir: File,
    identity: DirectoryId,
    children: Vec<(String, EntryKind)>,
}

impl Level {
    fn new(dir: File, check: &impl Fn() -> io::Result<()>) -> io::Result<Self> {
        let identity = id(&dir)?;
        check()?;
        let mut cursor = Cursor::open(directory(&dir, ".")?.into())?;
        let mut children = Vec::new();
        loop {
            guard(&dir, identity, check)?;
            let Some(entry) = cursor.next_entry()? else {
                break;
            };
            let mut name = String::new();
            name.try_reserve_exact(entry.name.len())
                .map_err(io::Error::other)?;
            name.push_str(entry.name);
            children.try_reserve(1).map_err(io::Error::other)?;
            children.push((name, entry.kind));
        }
        children.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        if children.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(changed());
        }
        Ok(Self {
            dir,
            identity,
            children,
        })
    }
}

pub(super) fn guard(
    dir: &File,
    expected: DirectoryId,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    check()?;
    expected
        .guard(id(dir)?, true, true, false)
        .map_err(|_| changed())
}

#[derive(Default)]
struct Walk {
    digest: TreeDigest,
    // Ordinal and remaining names of each inode. Outside links are refused.
    files: FastMap<(u64, u64), (u64, u64)>,
}

impl Walk {
    fn file(
        &mut self,
        depth: usize,
        name: &str,
        mut file: File,
        expected: &std::fs::Metadata,
    ) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() || inode(&meta) != inode(expected) {
            return Err(changed());
        }
        if let Some((ordinal, remaining)) = self.files.get_mut(&inode(&meta)) {
            *remaining = remaining.checked_sub(1).ok_or_else(changed)?;
            self.digest.hard_link(depth, name, *ordinal);
        } else {
            let mut hash = blake3::Hasher::new();
            if io::copy(&mut file, &mut hash)? != meta.len() {
                return Err(changed());
            }
            self.digest
                .regular(depth, name, attributes(&meta)?, hash.finalize().as_bytes());
            self.files.try_reserve(1).map_err(io::Error::other)?;
            self.files.insert(
                inode(&meta),
                (
                    self.files.len() as u64,
                    meta.nlink().checked_sub(1).ok_or_else(changed)?,
                ),
            );
        }
        Ok(())
    }

    fn link(&mut self, depth: usize, name: &str, link: &File) -> io::Result<()> {
        let mut buf = [0_u8; libc::PATH_MAX as usize];
        // SAFETY: The descriptor pins the link itself. An empty path reads
        // that link and the buffer covers exactly the supplied capacity.
        let size = unsafe {
            libc::readlinkat(
                link.as_raw_fd(),
                c"".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        let size = usize::try_from(size).map_err(|_| io::Error::last_os_error())?;
        if size == buf.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.digest.symbolic_link(depth, name, &buf[..size]);
        Ok(())
    }
}

pub(super) fn measure(root: &File, check: &impl Fn() -> io::Result<()>) -> io::Result<TreePin> {
    check()?;
    let pin = id(root)?;
    let mut walk = Walk::default();
    walk.digest.directory(0, "", attributes(&root.metadata()?)?);
    let mut stack = Vec::new();
    stack.try_reserve(1).map_err(io::Error::other)?;
    stack.push(Level::new(root.try_clone()?, check)?);
    while !stack.is_empty() {
        let depth = stack.len();
        let level = stack.last_mut().ok_or_else(changed)?;
        let Some((name, kind)) = level.children.pop() else {
            guard(&level.dir, level.identity, check)?;
            stack.pop();
            continue;
        };
        let parent = || guard(&level.dir, level.identity, check);
        parent()?;
        let handle = child(&level.dir, &name, libc::O_PATH, 0)?;
        let meta = handle.metadata()?;
        parent()?;
        match kind {
            EntryKind::Directory if meta.is_dir() => {
                let dir = directory(&level.dir, &name)?;
                if inode(&dir.metadata()?) != inode(&meta) {
                    return Err(changed());
                }
                walk.digest.directory(depth, &name, attributes(&meta)?);
                stack.try_reserve(1).map_err(io::Error::other)?;
                stack.push(Level::new(dir, check)?);
            }
            EntryKind::File if meta.is_file() => {
                let file = child(&level.dir, &name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
                walk.file(depth, &name, file, &meta)?;
            }
            EntryKind::Link if meta.is_symlink() && meta.nlink() == 1 => {
                walk.link(depth, &name, &handle)?;
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
    }
    guard(root, pin, check)?;
    if walk.files.values().any(|&(_, remaining)| remaining != 0) {
        return Err(changed());
    }
    Ok(TreePin {
        root: pin,
        digest: walk.digest.finish(),
    })
}

/// Observe an existing destination before granting replacement authority.
/// Use a single component and an exclusively held parent directory.
/// The pin covers symbolic link contents without following the links.
/// It proves neither target existence nor confinement. Before trusting
/// the old tree, independently authorize any traversal of those links.
///
/// # Errors
/// Refuse unsupported entries, hard links with names outside the tree,
/// changed identities, missing custody and incomplete observations.
pub fn inspect(parent: &File, destination: &str, custody: &impl Custody) -> io::Result<TreePin> {
    super::component(destination)?;
    let parent_id = id(parent)?;
    let check = || guard(parent, parent_id, &|| custody.check(parent));
    check()?;
    let dir = directory(parent, destination)?;
    let pin = measure(&dir, &check)?;
    check()?;
    if id(&directory(parent, destination)?)? != pin.root {
        return Err(changed());
    }
    Ok(pin)
}
