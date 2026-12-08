use std::hash::{BuildHasher, Hash};
use std::ops::Index;

use hashbrown::{HashTable, hash_table::Entry};
use ruff_index::{Idx, IndexVec};
use rustc_hash::FxBuildHasher;

#[derive(Debug)]
pub(crate) struct InternedNodes<I: Idx, N> {
    nodes: IndexVec<I, N>,
    ids: HashTable<I>,
}

impl<I: Idx, N> Default for InternedNodes<I, N> {
    fn default() -> Self {
        Self {
            nodes: IndexVec::default(),
            ids: HashTable::default(),
        }
    }
}

impl<I: Idx, N> InternedNodes<I, N> {
    pub(crate) const fn len(&self) -> usize {
        self.nodes.raw.len()
    }

    pub(crate) fn into_node_iterator(self) -> impl Iterator<Item = N> {
        self.nodes.into_iter()
    }

    pub(crate) fn into_nodes_boxed_slice(self) -> Box<[N]> {
        self.nodes.raw.into_boxed_slice()
    }
}

impl<I: Idx, N: Eq + Hash> InternedNodes<I, N> {
    pub(crate) fn find(&self, node: &N) -> Option<I> {
        self.ids
            .find(FxBuildHasher.hash_one(node), |id| self.nodes[*id].eq(node))
            .copied()
    }

    pub(crate) fn intern(&mut self, node: N) -> (I, bool) {
        let nodes = &mut self.nodes;
        match self.ids.entry(
            FxBuildHasher.hash_one(&node),
            |id| nodes[*id].eq(&node),
            |id| FxBuildHasher.hash_one(&nodes[*id]),
        ) {
            Entry::Occupied(entry) => (*entry.get(), false),
            Entry::Vacant(entry) => {
                let id = nodes.push(node);
                entry.insert(id);
                (id, true)
            }
        }
    }
}

impl<I: Idx, N> Index<I> for InternedNodes<I, N> {
    type Output = N;

    fn index(&self, id: I) -> &N {
        &self.nodes[id]
    }
}
