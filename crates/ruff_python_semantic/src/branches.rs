use std::ops::Index;

use ruff_index::{IndexVec, newtype_index};

#[doc = " ID uniquely identifying a branch in a program."]
#[doc = ""]
#[doc = " For example, given:"]
#[doc = " ```python"]
#[doc = " if x > 0:"]
#[doc = "     pass"]
#[doc = " elif x > 1:"]
#[doc = "     pass"]
#[doc = " else:"]
#[doc = "     pass"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Each of the three arms of the `if`-`elif`-`else` would be considered a branch, and would be"]
#[doc = " assigned their own unique [`BranchId`]."]
#[newtype_index]
#[derive(Ord, PartialOrd)]
pub struct BranchId;

#[derive(Debug, Default)]
pub(crate) struct Branches(IndexVec<BranchId, Option<BranchId>>);

impl Branches {
    pub(crate) fn insert(&mut self, parent: Option<BranchId>) -> BranchId {
        self.0.push(parent)
    }

    #[inline]
    pub(crate) fn parent_id(&self, node_id: BranchId) -> Option<BranchId> {
        self.0[node_id]
    }

    pub(crate) fn ancestor_ids(&self, node_id: BranchId) -> impl Iterator<Item = BranchId> + '_ {
        std::iter::successors(Some(node_id), |&node_id| self.0[node_id])
    }
}

impl Index<BranchId> for Branches {
    type Output = Option<BranchId>;

    #[inline]
    fn index(&self, index: BranchId) -> &Self::Output {
        &self.0[index]
    }
}
