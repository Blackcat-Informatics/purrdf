// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verification for the archive's pure SLH-DSA-SHA2-256s signature (FIPS 205).
use purrdf_hash::sha2::{Sha256, Sha512};

type Node = [u8; 32];
const FORS_TREES: usize = 22;
const FORS_HEIGHT: usize = 14;
const XMSS_HEIGHT: usize = 8;
const LAYERS: usize = 8;
const WOTS_DIGITS: usize = 67;
const NODES: usize = 1 + FORS_TREES * (1 + FORS_HEIGHT) + LAYERS * (WOTS_DIGITS + XMSS_HEIGHT);

#[derive(Clone, Copy)]
struct Address {
    layer: u8,
    tree: u64,
    kind: u8,
    key_pair: u32,
}

impl Address {
    fn encoded(self, height_or_chain: u32, node_or_hash: u32) -> [u8; 22] {
        let mut address = [0; 22];
        address[0] = self.layer;
        address[1..9].copy_from_slice(&self.tree.to_be_bytes());
        address[9] = self.kind;
        address[10..14].copy_from_slice(&self.key_pair.to_be_bytes());
        address[14..18].copy_from_slice(&height_or_chain.to_be_bytes());
        address[18..].copy_from_slice(&node_or_hash.to_be_bytes());
        address
    }
}

struct TreeHash {
    f: Sha256,
    h: Sha512,
}

impl TreeHash {
    fn new(seed: &[u8]) -> Self {
        let mut f = Sha256::new();
        f.update(seed);
        f.update(&[0; 32]);
        let mut h = Sha512::new();
        h.update(seed);
        h.update(&[0; 96]);
        Self { f, h }
    }

    fn leaf(&self, addr: &[u8; 22], value: &[u8]) -> Node {
        let mut h = self.f.clone();
        h.update(addr);
        h.update(value);
        h.finalize()
    }

    fn parent(&self, addr: &[u8; 22], nodes: &[Node]) -> Node {
        let mut h = self.h.clone();
        h.update(addr);
        for n in nodes {
            h.update(n);
        }
        let result = h.finalize();
        result[..32]
            .try_into()
            .expect("SHA-512 has a 32-byte prefix")
    }

    fn ascend(&self, mut node: Node, addr: Address, mut index: u32, auth: &[Node]) -> Node {
        for (height, sibling) in auth.iter().enumerate() {
            let pair = if index & 1 == 0 {
                [node, *sibling]
            } else {
                [*sibling, node]
            };
            index >>= 1;
            node = self.parent(&addr.encoded(height as u32 + 1, index), &pair);
        }
        node
    }

    fn fors_root(&self, digest: &[u8], sig: &[Node], addr: Address) -> Node {
        let mut roots = [[0; 32]; FORS_TREES];
        for (i, (root, path)) in roots
            .iter_mut()
            .zip(sig.as_chunks::<{ 1 + FORS_HEIGHT }>().0)
            .enumerate()
        {
            let mut index = i as u32;
            for bit in i * FORS_HEIGHT..(i + 1) * FORS_HEIGHT {
                index = (index << 1) | u32::from((digest[bit / 8] >> (7 - bit % 8)) & 1);
            }
            let leaf = self.leaf(&addr.encoded(0, index), &path[0]);
            *root = self.ascend(leaf, addr, index, &path[1..]);
        }
        self.parent(&Address { kind: 4, ..addr }.encoded(0, 0), &roots)
    }

    fn wots_leaf(&self, msg: &Node, sig: &[Node], addr: Address) -> Node {
        let mut digits = [0; WOTS_DIGITS];
        let mut checksum = 0u16;
        for (&byte, dst) in msg.iter().zip(digits[..64].as_chunks_mut::<2>().0) {
            dst[0] = byte >> 4;
            dst[1] = byte & 15;
            checksum += u16::from(30 - dst[0] - dst[1]);
        }
        digits[64] = (checksum >> 8) as u8;
        digits[65] = (checksum >> 4) as u8 & 15;
        digits[66] = checksum as u8 & 15;
        let mut values = [[0; 32]; WOTS_DIGITS];
        for (i, ((dst, &start), &digit)) in values.iter_mut().zip(sig).zip(&digits).enumerate() {
            *dst = start;
            for step in digit..15 {
                *dst = self.leaf(&addr.encoded(i as u32, u32::from(step)), dst);
            }
        }
        self.parent(&Address { kind: 1, ..addr }.encoded(0, 0), &values)
    }
}

pub(super) fn verify(public: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
    let Ok(context_length) = u8::try_from(context.len()) else {
        return false;
    };
    let (sig, remainder) = signature.as_chunks::<32>();
    if public.len() != 64 || !remainder.is_empty() || sig.len() != NODES {
        return false;
    }
    let seed = &public[..32];
    let mut inner = Sha512::new();
    inner.update(&sig[0]);
    inner.update(public);
    inner.update(&[0, context_length]); // FIPS 205 pure-message domain.
    inner.update(context);
    inner.update(message);
    let mut mgf = Sha512::new();
    mgf.update(&sig[0]);
    mgf.update(seed);
    mgf.update(&inner.finalize());
    mgf.update(&0u32.to_be_bytes()); // All 47 digest bytes fit the first MGF1 block.
    let digest = mgf.finalize();

    let mut tree = digest[39..46]
        .iter()
        .fold(0u64, |v, b| (v << 8) | u64::from(*b));
    let mut leaf = u32::from(digest[46]);
    let tree_hash = TreeHash::new(seed);
    let fors_end = 1 + FORS_TREES * (1 + FORS_HEIGHT);
    let mut node = tree_hash.fors_root(
        &digest[..39],
        &sig[1..fors_end],
        Address {
            layer: 0,
            tree,
            kind: 3,
            key_pair: leaf,
        },
    );
    for (layer, path) in sig[fors_end..]
        .as_chunks::<{ WOTS_DIGITS + XMSS_HEIGHT }>()
        .0
        .iter()
        .enumerate()
    {
        let addr = Address {
            layer: layer as u8,
            tree,
            kind: 0,
            key_pair: leaf,
        };
        let wots = tree_hash.wots_leaf(&node, &path[..WOTS_DIGITS], addr);
        node = tree_hash.ascend(
            wots,
            Address {
                kind: 2,
                key_pair: 0,
                ..addr
            },
            leaf,
            &path[WOTS_DIGITS..],
        );
        leaf = (tree & 255) as u32;
        tree >>= XMSS_HEIGHT;
    }
    node == public[32..]
}
