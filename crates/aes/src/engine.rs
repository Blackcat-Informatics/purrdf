// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The two primitives both modes are built from, dispatched over the path:
//! an expanded AES-256 key ([`Keys`]) and a keyed universal hash ([`PolyKey`]).

use purrdf_hash::SecretArray;

use crate::soft::{self, Counter};
use crate::{Block, NONCE_LEN, ROUND_KEY_BYTES, TAG_LEN};

/// A path whose instructions the processor has been shown to run.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Engine {
    Portable,
    #[cfg(target_arch = "x86_64")]
    X86(crate::x86::Cpu),
    #[cfg(target_arch = "x86_64")]
    X86Vaes(crate::x86::Vaes),
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    Aarch64(crate::aarch64::Cpu),
}

enum Schedule {
    Planes(soft::PlaneKeys),
    #[cfg_attr(
        not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )),
        expect(dead_code, reason = "only the hardware paths hold a byte schedule")
    )]
    Bytes(SecretArray<u8, ROUND_KEY_BYTES>),
}

/// An expanded AES-256 key. The round keys are overwritten on drop.
pub(crate) struct Keys {
    engine: Engine,
    schedule: Schedule,
}

impl Keys {
    pub(crate) fn new(engine: Engine, key: &[u8; 32]) -> Self {
        let schedule = match engine {
            Engine::Portable => Schedule::Planes(soft::schedule(key)),
            #[cfg(target_arch = "x86_64")]
            Engine::X86(cpu) | Engine::X86Vaes(crate::x86::Vaes(cpu)) => {
                Schedule::Bytes(cpu.expand(key))
            }
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            Engine::Aarch64(cpu) => Schedule::Bytes(cpu.expand(key)),
        };
        Self { engine, schedule }
    }

    /// Encrypts each block in place (the raw block cipher).
    pub(crate) fn encrypt_blocks(&self, blocks: &mut [Block]) {
        match (&self.schedule, self.engine) {
            (Schedule::Planes(keys), _) => soft::encrypt_blocks(keys, blocks),
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu) | Engine::X86Vaes(crate::x86::Vaes(cpu))) => {
                cpu.encrypt_blocks(rk, blocks);
            }
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            (Schedule::Bytes(rk), Engine::Aarch64(cpu)) => cpu.encrypt_blocks(rk, blocks),
            _ => unreachable!("a schedule is built by the engine that reads it"),
        }
    }

    pub(crate) fn encrypt_block(&self, block: &Block) -> Block {
        let mut out = [*block];
        self.encrypt_blocks(&mut out);
        out[0]
    }

    /// Exclusive-ors the key stream of consecutive counter blocks, beginning
    /// at `start`, into `data` of any length.
    pub(crate) fn ctr(&self, layout: Counter, start: &Block, data: &mut [u8]) {
        match (&self.schedule, self.engine) {
            (Schedule::Planes(keys), _) => soft::ctr(keys, layout, start, data),
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu)) => cpu.ctr(layout, rk, start, data),
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86Vaes(vaes)) => vaes.ctr(layout, rk, start, data),
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            (Schedule::Bytes(rk), Engine::Aarch64(cpu)) => cpu.ctr(layout, rk, start, data),
            _ => unreachable!("a schedule is built by the engine that reads it"),
        }
    }

    /// GCM over whole blocks: the key stream from `start` (big-endian counter)
    /// is applied, and the ciphertext (the output when `ENC`, the input
    /// otherwise) is absorbed into `state` under `hash`.
    pub(crate) fn gcm<const ENC: bool>(
        &self,
        hash: &PolyKey,
        start: &Block,
        state: &mut Block,
        blocks: &mut [Block],
    ) {
        match (&self.schedule, self.engine) {
            (Schedule::Planes(keys), _) => {
                let bytes = blocks.as_flattened_mut();
                if ENC {
                    soft::ctr(keys, Counter::Gcm, start, bytes);
                    hash.absorb::<true>(state, blocks);
                } else {
                    hash.absorb::<true>(state, blocks);
                    soft::ctr(keys, Counter::Gcm, start, blocks.as_flattened_mut());
                }
            }
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu)) => {
                cpu.gcm(ENC, rk, &hash.powers, start, state, blocks);
            }
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86Vaes(vaes)) => {
                vaes.gcm(ENC, rk, &hash.powers, start, state, blocks);
            }
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            (Schedule::Bytes(rk), Engine::Aarch64(cpu)) => {
                cpu.gcm(ENC, rk, &hash.powers, start, state, blocks);
            }
            _ => unreachable!("a schedule is built by the engine that reads it"),
        }
    }

    /// One whole GCM message: `buffer` is encrypted (`ENC`) or decrypted in
    /// place and the tag over `aad` and the ciphertext is returned. The x86
    /// paths run it as one kernel; the others compose the primitives.
    pub(crate) fn gcm_message<const ENC: bool>(
        &self,
        hash: &PolyKey,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> [u8; TAG_LEN] {
        match (&self.schedule, self.engine) {
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu)) => {
                cpu.gcm_message(ENC, rk, &hash.powers, nonce, aad, buffer)
            }
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86Vaes(vaes)) => {
                vaes.gcm_message(ENC, rk, &hash.powers, nonce, aad, buffer)
            }
            _ => self.gcm_composed::<ENC>(hash, nonce, aad, buffer),
        }
    }

    /// The per-nonce GCM-SIV keys (RFC 8452 section 4) of this key-generating
    /// key: the POLYVAL key and the AES-256 message-encryption key.
    pub(crate) fn derive_siv(&self, nonce: &[u8; NONCE_LEN]) -> (PolyKey, Self) {
        let engine = self.engine;
        match (&self.schedule, engine) {
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu) | Engine::X86Vaes(crate::x86::Vaes(cpu))) => {
                let mut powers = SecretArray::new([0u8; 128]);
                let mut round_keys = SecretArray::new([0u8; ROUND_KEY_BYTES]);
                cpu.derive(rk, nonce, &mut powers, &mut round_keys);
                (
                    PolyKey { engine, powers },
                    Self {
                        engine,
                        schedule: Schedule::Bytes(round_keys),
                    },
                )
            }
            _ => {
                let mut blocks = SecretArray::new([[0u8; 16]; 6]);
                for (i, block) in (0u32..).zip(blocks.iter_mut()) {
                    let index = i.to_le_bytes();
                    *block = core::array::from_fn(|k| if k < 4 { index[k] } else { nonce[k - 4] });
                }
                self.encrypt_blocks(&mut blocks[..]);
                let mut auth = SecretArray::new([0u8; 16]);
                let mut encryption = SecretArray::new([0u8; 32]);
                for (i, block) in blocks.iter().enumerate() {
                    let half = &block[..8];
                    match i {
                        0 => auth[..8].copy_from_slice(half),
                        1 => auth[8..].copy_from_slice(half),
                        _ => encryption[8 * (i - 2)..8 * (i - 1)].copy_from_slice(half),
                    }
                }
                (PolyKey::new(engine, &auth), Self::new(engine, &encryption))
            }
        }
    }

    /// One whole GCM-SIV message under derived keys (`self` encrypts, `auth`
    /// hashes). `tag` is the tag to open when decrypting; on return it holds the
    /// tag the message computes. The x86 paths run it as one kernel.
    pub(crate) fn siv_message<const ENC: bool>(
        &self,
        auth: &PolyKey,
        frame: (&[u8; NONCE_LEN], &[u8]),
        buffer: &mut [u8],
        tag: &mut Block,
    ) {
        match (&self.schedule, self.engine) {
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86(cpu)) => {
                cpu.siv_message(ENC, rk, &auth.powers, frame, buffer, tag);
            }
            #[cfg(target_arch = "x86_64")]
            (Schedule::Bytes(rk), Engine::X86Vaes(vaes)) => {
                vaes.siv_message(ENC, rk, &auth.powers, frame, buffer, tag);
            }
            _ => {
                if !ENC {
                    self.ctr(Counter::Siv, &siv_counter(tag), buffer);
                }
                *tag = self.siv_tag(auth, frame, buffer);
                if ENC {
                    self.ctr(Counter::Siv, &siv_counter(tag), buffer);
                }
            }
        }
    }

    /// The GCM-SIV tag: POLYVAL over the padded associated data, the padded
    /// plaintext and the bit lengths, masked with the nonce and encrypted.
    fn siv_tag(
        &self,
        auth: &PolyKey,
        (nonce, aad): (&[u8; NONCE_LEN], &[u8]),
        plaintext: &[u8],
    ) -> Block {
        let mut state = [0u8; 16];
        siv_absorb_padded(auth, &mut state, aad);
        siv_absorb_padded(auth, &mut state, plaintext);
        let lengths = soft::join(
            ((aad.len() as u64) * 8).to_le_bytes(),
            ((plaintext.len() as u64) * 8).to_le_bytes(),
        );
        auth.absorb::<false>(&mut state, &[lengths]);
        for (byte, n) in state.iter_mut().zip(nonce) {
            *byte ^= n;
        }
        state[15] &= 0x7f;
        self.encrypt_block(&state)
    }

    fn gcm_composed<const ENC: bool>(
        &self,
        hash: &PolyKey,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> [u8; TAG_LEN] {
        let length = buffer.len();
        let (blocks, tail) = buffer.as_chunks_mut::<16>();
        let mut state = [0u8; 16];
        absorb_padded(hash, &mut state, aad);
        let start = counter_block(nonce, 2);
        self.gcm::<ENC>(hash, &start, &mut state, blocks);
        if !tail.is_empty() {
            if !ENC {
                absorb_padded(hash, &mut state, tail);
            }
            let next =
                Counter::Gcm.advance(&start, u32::try_from(blocks.len()).unwrap_or(u32::MAX));
            self.ctr(Counter::Gcm, &next, tail);
            if ENC {
                absorb_padded(hash, &mut state, tail);
            }
        }
        let lengths = soft::join(
            ((aad.len() as u64) * 8).to_be_bytes(),
            ((length as u64) * 8).to_be_bytes(),
        );
        hash.absorb::<true>(&mut state, &[lengths]);
        state.reverse();
        let mask = self.encrypt_block(&counter_block(nonce, 1));
        core::array::from_fn(|i| state[i] ^ mask[i])
    }
}

fn siv_absorb_padded(key: &PolyKey, state: &mut Block, data: &[u8]) {
    let (blocks, rest) = data.as_chunks::<16>();
    key.absorb::<false>(state, blocks);
    if !rest.is_empty() {
        key.absorb::<false>(state, &[soft::partial_block(rest)]);
    }
}

/// The first GCM-SIV counter block: the tag with its top bit set.
fn siv_counter(tag: &Block) -> Block {
    let mut block = *tag;
    block[15] |= 0x80;
    block
}

/// Absorbs `data` into the GHASH state, zero-padding a final partial block.
fn absorb_padded(hash: &PolyKey, state: &mut Block, data: &[u8]) {
    let (blocks, rest) = data.as_chunks::<16>();
    hash.absorb::<true>(state, blocks);
    if !rest.is_empty() {
        hash.absorb::<true>(state, &[soft::partial_block(rest)]);
    }
}

fn counter_block(nonce: &[u8; NONCE_LEN], counter: u32) -> Block {
    let mut block = [0u8; 16];
    block[..NONCE_LEN].copy_from_slice(nonce);
    block[NONCE_LEN..].copy_from_slice(&counter.to_be_bytes());
    block
}

/// A POLYVAL key with the powers aggregated reductions need, in the sense of
/// `dot`. Read slot `j` as `h^(8-j)`; the portable path keeps only `h`, and the
/// x86 paths keep the four lowest powers and derive the rest for a long hash.
/// Overwritten on drop.
pub(crate) struct PolyKey {
    engine: Engine,
    powers: SecretArray<u8, 128>,
}

impl PolyKey {
    /// The POLYVAL key `h`, as RFC 8452 states it.
    pub(crate) fn new(engine: Engine, h: &Block) -> Self {
        let powers = match engine {
            Engine::Portable => {
                let mut out = [0u8; 128];
                out.as_chunks_mut::<16>().0[7] = soft::block_of(soft::element(h));
                out
            }
            #[cfg(target_arch = "x86_64")]
            Engine::X86(cpu) | Engine::X86Vaes(crate::x86::Vaes(cpu)) => cpu.powers(h),
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            Engine::Aarch64(cpu) => cpu.powers(h),
        };
        Self {
            engine,
            powers: SecretArray::new(powers),
        }
    }

    /// The POLYVAL key that makes byte-reversed blocks compute GHASH under the
    /// hash subkey `h`.
    pub(crate) fn for_ghash(engine: Engine, h: &Block) -> Self {
        Self::new(engine, &soft::ghash_key(h))
    }

    /// `S = dot(S ^ X, h)` for every block; with `REVERSED` each block is read
    /// byte-reversed (the GHASH view).
    pub(crate) fn absorb<const REVERSED: bool>(&self, state: &mut Block, blocks: &[Block]) {
        match self.engine {
            Engine::Portable => {
                let slots = self.powers.as_chunks::<16>().0;
                soft::absorb::<REVERSED>(&slots[7], state, blocks);
            }
            #[cfg(target_arch = "x86_64")]
            Engine::X86(cpu) => cpu.absorb(REVERSED, &self.powers, state, blocks),
            #[cfg(target_arch = "x86_64")]
            Engine::X86Vaes(vaes) => vaes.absorb(REVERSED, &self.powers, state, blocks),
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            Engine::Aarch64(cpu) => cpu.absorb(REVERSED, &self.powers, state, blocks),
        }
    }
}
