use std::ops::Deref;

use bitflags::bitflags;

use ruff_index::{IndexSlice, IndexVec, newtype_index};
use ruff_python_ast::ExprContext;
use ruff_text_size::{Ranged, TextRange};

use crate::binding::BindingId;
use crate::scope::ScopeId;
use crate::{Exceptions, NodeId, SemanticModelFlags};

#[derive(Debug, Clone)]
pub struct ResolvedReference {
    node_id: Option<NodeId>,
    scope_id: ScopeId,
    ctx: ExprContext,
    flags: SemanticModelFlags,
    range: TextRange,
}

impl ResolvedReference {
    pub const fn expression_id(&self) -> Option<NodeId> {
        self.node_id
    }

    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    pub const fn is_load(&self) -> bool {
        self.ctx.is_load()
    }

    pub const fn in_typing_context(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::TYPING_CONTEXT)
    }

    pub const fn in_runtime_context(&self) -> bool {
        !self.flags.intersects(SemanticModelFlags::TYPING_CONTEXT)
    }

    pub const fn in_typing_only_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::TYPING_ONLY_ANNOTATION)
    }

    pub const fn in_runtime_evaluated_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::RUNTIME_EVALUATED_ANNOTATION)
    }

    pub const fn in_runtime_ambiguous_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::RUNTIME_AMBIGUOUS_ANNOTATION)
    }

    pub const fn in_string_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::STRING_TYPE_DEFINITION)
    }

    pub const fn in_type_definition(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::TYPE_DEFINITION)
    }

    pub const fn in_type_checking_block(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::TYPE_CHECKING_BLOCK)
    }

    pub const fn in_dunder_all_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::DUNDER_ALL_DEFINITION)
    }

    pub const fn in_annotated_type_alias_value(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::ANNOTATED_TYPE_ALIAS)
    }

    pub const fn in_assert_statement(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::ASSERT_STATEMENT)
    }
}

impl Ranged for ResolvedReference {
    fn range(&self) -> TextRange {
        self.range
    }
}

#[newtype_index]
pub struct ResolvedReferenceId;

#[derive(Debug, Default)]
pub(crate) struct ResolvedReferences(IndexVec<ResolvedReferenceId, ResolvedReference>);

impl ResolvedReferences {
    pub(crate) fn push(
        &mut self,
        scope_id: ScopeId,
        node_id: Option<NodeId>,
        ctx: ExprContext,
        flags: SemanticModelFlags,
        range: TextRange,
    ) -> ResolvedReferenceId {
        self.0.push(ResolvedReference {
            node_id,
            scope_id,
            ctx,
            flags,
            range,
        })
    }
}

impl Deref for ResolvedReferences {
    type Target = IndexSlice<ResolvedReferenceId, ResolvedReference>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct UnresolvedReference {
    range: TextRange,
    exceptions: Exceptions,
    annotation_binding_id: Option<BindingId>,
    flags: UnresolvedReferenceFlags,
}

impl UnresolvedReference {
    pub fn name<'a>(&self, source: &'a str) -> &'a str {
        &source[self.range]
    }

    pub const fn range(&self) -> TextRange {
        self.range
    }

    pub const fn exceptions(&self) -> Exceptions {
        self.exceptions
    }

    pub const fn annotation_binding_id(&self) -> Option<BindingId> {
        self.annotation_binding_id
    }

    pub const fn is_wildcard_import(&self) -> bool {
        self.flags
            .contains(UnresolvedReferenceFlags::WILDCARD_IMPORT)
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug)]
    pub struct UnresolvedReferenceFlags: u8 {
        #[doc = " The unresolved reference may be resolved by a wildcard import."]
        #[doc = ""]
        #[doc = " For example, the reference `x` in the following code may be resolved by the wildcard"]
        #[doc = " import of `module`:"]
        #[doc = " ```python"]
        #[doc = " from module import *"]
        #[doc = ""]
        #[doc = " print(x)"]
        #[doc = " ```"]
        const WILDCARD_IMPORT = 1 << 0;
    }
}

#[derive(Debug, Default)]
pub(crate) struct UnresolvedReferences(Vec<UnresolvedReference>);

impl UnresolvedReferences {
    pub(crate) fn push(
        &mut self,
        range: TextRange,
        exceptions: Exceptions,
        annotation_binding_id: Option<BindingId>,
        flags: UnresolvedReferenceFlags,
    ) {
        self.0.push(UnresolvedReference {
            range,
            exceptions,
            annotation_binding_id,
            flags,
        });
    }
}

impl Deref for UnresolvedReferences {
    type Target = Vec<UnresolvedReference>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
