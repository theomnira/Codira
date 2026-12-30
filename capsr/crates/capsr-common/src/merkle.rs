//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Streaming two-level Merkle tree (4 KiB leaves, 2 MiB nodes of 512 leaves, one root bound to the total length).

use crate::{
    consts::{LEAVES_PER_NODE, PAGE_SIZE},
    hash::{leaf_hash, node_hash, root_hash, Hash32},
};

/// Builds a root from a stream of leaf hashes in O(nodes) memory.
#[derive(Debug, Default, Clone)]
pub struct MerkleBuilder {
    pending: Vec<Hash32>,
    nodes: Vec<Hash32>,
    leaves: u64,
}

impl MerkleBuilder {
    /// Empty tree.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the next leaf (already a leaf hash).
    pub fn push_leaf(&mut self, leaf: Hash32) {
        self.pending.push(leaf);
        self.leaves += 1;
        if self.pending.len() as u64 == LEAVES_PER_NODE {
            self.nodes.push(node_hash(&self.pending));
            self.pending.clear();
        }
    }

    /// Hashes `page` as a leaf and adds it.
    pub fn push_page(&mut self, page: &[u8]) -> Hash32 {
        let l = leaf_hash(page);
        self.push_leaf(l);
        l
    }

    /// Number of leaves so far.
    pub fn leaves(&self) -> u64 {
        self.leaves
    }

    /// Finishes the tree; `total_len` is the byte length the leaves cover
    /// (`leaves * PAGE_SIZE` for page streams; saturates on absurd input).
    pub fn finish(mut self) -> Hash32 {
        if !self.pending.is_empty() {
            self.nodes.push(node_hash(&self.pending));
        }
        root_hash(&self.nodes, self.leaves.saturating_mul(PAGE_SIZE))
    }
}

/// Root of a list of leaf hashes (non-streaming convenience).
pub fn root_of_leaves(leaves: &[Hash32]) -> Hash32 {
    let mut b = MerkleBuilder::new();
    for l in leaves {
        b.push_leaf(*l);
    }
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(n: u64) -> Vec<Hash32> {
        (0..n).map(|i| leaf_hash(&i.to_le_bytes())).collect()
    }

    #[test]
    fn node_boundaries() {
        // 512 leaves = exactly one node; 513 = two nodes.
        let l = leaves(513);
        let one = root_of_leaves(&l[..512]);
        assert_eq!(one, root_hash(&[node_hash(&l[..512])], 512 * 4096));
        let two = root_of_leaves(&l);
        assert_eq!(
            two,
            root_hash(&[node_hash(&l[..512]), node_hash(&l[512..])], 513 * 4096)
        );
        assert_ne!(one, two);
    }

    #[test]
    fn order_matters_and_empty_is_defined() {
        let l = leaves(3);
        let mut r = l.clone();
        r.swap(0, 2);
        assert_ne!(root_of_leaves(&l), root_of_leaves(&r));
        assert_eq!(root_of_leaves(&[]), root_hash(&[], 0));
    }
}
