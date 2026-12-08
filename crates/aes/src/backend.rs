// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The named execution paths and the one-time choice among them.

use core::fmt;
use std::sync::OnceLock;

use crate::engine::Engine;

/// An execution path of both ciphers.
///
/// Every path computes the same bytes; they differ only in the instructions
/// they run. [`Backend::selected`] is the path the constructors use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// Bit-sliced AES and integer carry-less multiplication, in safe Rust.
    Portable,
    /// x86-64 AES-NI and `pclmulqdq`, eight blocks in flight.
    X86Aesni,
    /// x86-64 VAES and `vpclmulqdq` on 256-bit vectors, two blocks per register.
    X86Vaes,
    /// Armv8 AES and PMULL.
    Aarch64Aes,
}

impl Backend {
    /// The token that proves this path's instructions exist, if they do.
    pub(crate) fn engine(self) -> Option<Engine> {
        match self {
            Self::Portable => Some(Engine::Portable),
            #[cfg(target_arch = "x86_64")]
            Self::X86Aesni => crate::x86::Cpu::detect().map(Engine::X86),
            #[cfg(target_arch = "x86_64")]
            Self::X86Vaes => crate::x86::Vaes::detect().map(Engine::X86Vaes),
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            Self::Aarch64Aes => crate::aarch64::Cpu::detect().map(Engine::Aarch64),
            #[allow(
                unreachable_patterns,
                reason = "the other paths exist on other targets"
            )]
            _ => None,
        }
    }

    /// The path this process runs, chosen once from the processor: the widest
    /// available, else [`Backend::Portable`].
    #[must_use]
    pub fn selected() -> Self {
        static SELECTED: OnceLock<Backend> = OnceLock::new();
        *SELECTED.get_or_init(|| {
            <Self as purrdf_hash::Backend>::all_available()
                .next()
                .unwrap_or(Self::Portable)
        })
    }
}

impl purrdf_hash::Backend for Backend {
    const ALL: &'static [Self] = &[
        Self::X86Vaes,
        Self::X86Aesni,
        Self::Aarch64Aes,
        Self::Portable,
    ];

    fn selected() -> Self {
        Self::selected()
    }

    fn is_available(self) -> bool {
        self.engine().is_some()
    }

    fn name(self) -> &'static str {
        match self {
            Self::Portable => "portable",
            Self::X86Aesni => "x86-aesni",
            Self::X86Vaes => "x86-vaes",
            Self::Aarch64Aes => "aarch64-aes",
        }
    }
}

/// The requested path needs processor features this processor lacks, or
/// instructions this target does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendUnavailable(pub Backend);

impl fmt::Display for BackendUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {} AES path cannot run on this processor",
            purrdf_hash::Backend::name(self.0)
        )
    }
}

impl std::error::Error for BackendUnavailable {}

impl purrdf_hash::error::StructuredError for BackendUnavailable {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant("aes-backend-unavailable");
    }
}
