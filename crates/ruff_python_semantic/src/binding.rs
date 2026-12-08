use std::borrow::Cow;
use std::ops::{Deref, DerefMut};

use bitflags::bitflags;

use crate::all::DunderAllName;
use ruff_index::{IndexSlice, IndexVec, newtype_index};
use ruff_python_ast::helpers::extract_handled_exceptions;
use ruff_python_ast::name::QualifiedName;
use ruff_python_ast::{self as ast, Stmt};
use ruff_text_size::{Ranged, TextRange};

use crate::ScopeId;
use crate::context::ExecutionContext;
use crate::model::SemanticModel;
use crate::nodes::NodeId;
use crate::reference::ResolvedReferenceId;

#[derive(Debug, Clone)]
pub struct Binding<'a> {
    pub kind: BindingKind<'a>,
    pub range: TextRange,
    pub scope: ScopeId,
    pub context: ExecutionContext,
    pub source: Option<NodeId>,
    pub references: Vec<ResolvedReferenceId>,
    pub exceptions: Exceptions,
    pub flags: BindingFlags,
}

impl<'a> Binding<'a> {
    pub fn is_unused(&self) -> bool {
        self.references.is_empty()
    }

    pub fn is_used(&self) -> bool {
        !self.is_unused()
    }

    pub fn references(&self) -> impl Iterator<Item = ResolvedReferenceId> + '_ {
        self.references.iter().copied()
    }

    pub const fn is_explicit_export(&self) -> bool {
        self.flags.intersects(BindingFlags::EXPLICIT_EXPORT)
    }

    pub const fn is_external(&self) -> bool {
        self.flags.intersects(BindingFlags::EXTERNAL)
    }

    pub const fn is_lazy(&self) -> bool {
        self.flags.intersects(BindingFlags::LAZY)
    }

    pub const fn is_alias(&self) -> bool {
        self.flags.intersects(BindingFlags::ALIAS)
    }

    pub const fn is_nonlocal(&self) -> bool {
        self.flags.intersects(BindingFlags::NONLOCAL)
    }

    pub const fn is_global(&self) -> bool {
        self.flags.intersects(BindingFlags::GLOBAL)
    }

    pub const fn is_deleted(&self) -> bool {
        self.flags.intersects(BindingFlags::DELETED)
    }

    pub const fn is_invalid_all_format(&self) -> bool {
        self.flags.intersects(BindingFlags::INVALID_ALL_FORMAT)
    }

    pub const fn is_invalid_all_object(&self) -> bool {
        self.flags.intersects(BindingFlags::INVALID_ALL_OBJECT)
    }

    pub const fn is_unpacked_assignment(&self) -> bool {
        self.flags.intersects(BindingFlags::UNPACKED_ASSIGNMENT)
    }

    pub const fn is_unbound(&self) -> bool {
        matches!(
            self.kind,
            BindingKind::Annotation | BindingKind::Deletion | BindingKind::UnboundException(_)
        )
    }

    pub const fn is_private_declaration(&self) -> bool {
        self.flags.contains(BindingFlags::PRIVATE_DECLARATION)
    }

    pub const fn in_exception_handler(&self) -> bool {
        self.flags.contains(BindingFlags::IN_EXCEPT_HANDLER)
    }

    pub const fn in_assert_statement(&self) -> bool {
        self.flags.contains(BindingFlags::IN_ASSERT_STATEMENT)
    }

    pub const fn is_annotated_type_alias(&self) -> bool {
        self.flags.intersects(BindingFlags::ANNOTATED_TYPE_ALIAS)
    }

    pub const fn is_deferred_type_alias(&self) -> bool {
        self.flags.intersects(BindingFlags::DEFERRED_TYPE_ALIAS)
    }

    pub const fn is_type_alias(&self) -> bool {
        self.flags.intersects(BindingFlags::TYPE_ALIAS)
    }

    pub fn redefines(&self, existing: &Binding) -> bool {
        match &self.kind {
            BindingKind::Import(Import {
                qualified_name: redefinition,
            }) => {
                if let BindingKind::SubmoduleImport(SubmoduleImport {
                    qualified_name: definition,
                }) = &existing.kind
                {
                    return redefinition == definition;
                }
            }
            BindingKind::FromImport(FromImport {
                qualified_name: redefinition,
            }) => {
                if let BindingKind::SubmoduleImport(SubmoduleImport {
                    qualified_name: definition,
                }) = &existing.kind
                {
                    return redefinition == definition;
                }
            }
            BindingKind::SubmoduleImport(SubmoduleImport {
                qualified_name: redefinition,
            }) => match &existing.kind {
                BindingKind::Import(Import {
                    qualified_name: definition,
                })
                | BindingKind::SubmoduleImport(SubmoduleImport {
                    qualified_name: definition,
                }) => {
                    return redefinition == definition;
                }
                BindingKind::FromImport(FromImport {
                    qualified_name: definition,
                }) => {
                    return redefinition == definition;
                }
                _ => {}
            },
            BindingKind::Deletion
            | BindingKind::Annotation
            | BindingKind::FutureImport
            | BindingKind::Builtin => {
                return false;
            }
            BindingKind::Assignment | BindingKind::NamedExprAssignment => {
                if matches!(
                    existing.kind,
                    BindingKind::Assignment | BindingKind::NamedExprAssignment
                ) {
                    return false;
                }
            }
            _ => {}
        }
        matches!(
            existing.kind,
            BindingKind::ClassDefinition(_)
                | BindingKind::FunctionDefinition(_)
                | BindingKind::Import(_)
                | BindingKind::FromImport(_)
                | BindingKind::Assignment
                | BindingKind::NamedExprAssignment
        )
    }

    pub fn name<'b>(&self, source: &'b str) -> &'b str {
        &source[self.range]
    }

    pub fn statement<'b>(&self, semantic: &SemanticModel<'b>) -> Option<&'b Stmt> {
        self.source
            .map(|statement_id| semantic.statement(statement_id))
    }

    pub fn expression<'b>(&self, semantic: &SemanticModel<'b>) -> Option<&'b ast::Expr> {
        self.source
            .and_then(|expression_id| semantic.parent_expression(expression_id))
    }

    pub fn parent_range(&self, semantic: &SemanticModel) -> Option<TextRange> {
        self.statement(semantic).and_then(|parent| {
            if parent.is_import_from_stmt() {
                Some(parent.range())
            } else {
                None
            }
        })
    }

    pub fn as_any_import(&self) -> Option<AnyImport<'_, 'a>> {
        match &self.kind {
            BindingKind::Import(import) => Some(AnyImport::Import(import)),
            BindingKind::SubmoduleImport(import) => Some(AnyImport::SubmoduleImport(import)),
            BindingKind::FromImport(import) => Some(AnyImport::FromImport(import)),
            _ => None,
        }
    }
}

bitflags! {
    #[doc = " Flags on a [`Binding`]."]
    #[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
    pub struct BindingFlags: u16 {
        #[doc = " The binding represents an explicit re-export."]
        #[doc = ""]
        #[doc = " For example, the binding could be `FastAPI` in:"]
        #[doc = " ```python"]
        #[doc = " from fastapi import FastAPI as FastAPI"]
        #[doc = " ```"]
        const EXPLICIT_EXPORT = 1 << 0;

        #[doc = " The binding represents an external symbol, like an import or a builtin."]
        #[doc = ""]
        #[doc = " For example, the binding could be `FastAPI` in:"]
        #[doc = " ```python"]
        #[doc = " from fastapi import FastAPI"]
        #[doc = " ```"]
        const EXTERNAL = 1 << 1;

        #[doc = " The binding is an aliased symbol."]
        #[doc = ""]
        #[doc = " For example, the binding could be `app` in:"]
        #[doc = " ```python"]
        #[doc = " from fastapi import FastAPI as app"]
        #[doc = " ```"]
        const ALIAS = 1 << 2;

        #[doc = " The binding is `nonlocal` to the declaring scope. This could be a binding created by"]
        #[doc = " a `nonlocal` statement, or a binding that shadows such a binding."]
        #[doc = ""]
        #[doc = " For example, both of the bindings in the following function are `nonlocal`:"]
        #[doc = " ```python"]
        #[doc = " def f():"]
        #[doc = "     nonlocal x"]
        #[doc = "     x = 1"]
        #[doc = " ```"]
        const NONLOCAL = 1 << 3;

        #[doc = " The binding is `global`. This could be a binding created by a `global` statement, or a"]
        #[doc = " binding that shadows such a binding."]
        #[doc = ""]
        #[doc = " For example, both of the bindings in the following function are `global`:"]
        #[doc = " ```python"]
        #[doc = " def f():"]
        #[doc = "     global x"]
        #[doc = "     x = 1"]
        #[doc = " ```"]
        const GLOBAL = 1 << 4;

        #[doc = " The binding was deleted (i.e., the target of a `del` statement)."]
        #[doc = ""]
        #[doc = " For example, the binding could be `x` in:"]
        #[doc = " ```python"]
        #[doc = " del x"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " The semantic model will typically shadow a deleted binding via an additional binding"]
        #[doc = " with [`BindingKind::Deletion`]; however, conditional deletions (e.g.,"]
        #[doc = " `if condition: del x`) do _not_ generate a shadow binding. This flag is thus used to"]
        #[doc = " detect whether a binding was _ever_ deleted, even conditionally."]
        const DELETED = 1 << 5;

        #[doc = " The binding represents an export via `__all__`, but the assigned value uses an invalid"]
        #[doc = " expression (i.e., a non-container type)."]
        #[doc = ""]
        #[doc = " For example:"]
        #[doc = " ```python"]
        #[doc = " __all__ = 1"]
        #[doc = " ```"]
        const INVALID_ALL_FORMAT = 1 << 6;

        #[doc = " The binding represents an export via `__all__`, but the assigned value contains an"]
        #[doc = " invalid member (i.e., a non-string)."]
        #[doc = ""]
        #[doc = " For example:"]
        #[doc = " ```python"]
        #[doc = " __all__ = [1]"]
        #[doc = " ```"]
        const INVALID_ALL_OBJECT = 1 << 7;

        #[doc = " The binding represents a private declaration."]
        #[doc = ""]
        #[doc = " For example, the binding could be `_T` in:"]
        #[doc = " ```python"]
        #[doc = " _T = \"This is a private variable\""]
        #[doc = " ```"]
        const PRIVATE_DECLARATION = 1 << 8;

        #[doc = " The binding represents an unpacked assignment."]
        #[doc = ""]
        #[doc = " For example, the binding could be `x` in:"]
        #[doc = " ```python"]
        #[doc = " (x, y) = 1, 2"]
        #[doc = " ```"]
        const UNPACKED_ASSIGNMENT = 1 << 9;

        #[doc = " The binding took place inside an exception handling."]
        #[doc = ""]
        #[doc = " For example, the `x` binding in the following example"]
        #[doc = " would *not* have this flag set, but the `y` binding *would*:"]
        #[doc = " ```python"]
        #[doc = " try:"]
        #[doc = "     x = 42"]
        #[doc = " except RuntimeError:"]
        #[doc = "     y = 42"]
        #[doc = " ```"]
        const IN_EXCEPT_HANDLER = 1 << 10;

        #[doc = " The binding represents a [PEP 613] explicit type alias."]
        #[doc = ""]
        #[doc = " [PEP 613]: https://peps.python.org/pep-0613/"]
        const ANNOTATED_TYPE_ALIAS = 1 << 11;

        #[doc = " The binding represents a [PEP 695] type statement"]
        #[doc = ""]
        #[doc = " [PEP 695]: https://peps.python.org/pep-0695/#generic-type-alias"]
        const DEFERRED_TYPE_ALIAS = 1 << 12;

        #[doc = " The binding took place inside an `assert` statement"]
        #[doc = ""]
        #[doc = " For example, `x` in the following snippet:"]
        #[doc = " ```python"]
        #[doc = " assert (x := y**2) > 42, x"]
        #[doc = " ```"]
        const IN_ASSERT_STATEMENT = 1 << 13;

        #[doc = " The import was lazy when its binding was created."]
        const LAZY = 1 << 14;

        #[doc = " The binding represents any type alias."]
        const TYPE_ALIAS = Self::ANNOTATED_TYPE_ALIAS.bits() | Self::DEFERRED_TYPE_ALIAS.bits();
    }
}

impl Ranged for Binding<'_> {
    fn range(&self) -> TextRange {
        self.range
    }
}

#[newtype_index]
pub struct BindingId;

#[derive(Debug, Clone, Default)]
pub struct Bindings<'a>(IndexVec<BindingId, Binding<'a>>);

impl<'a> Bindings<'a> {
    pub(crate) fn reserve_exact(&mut self, additional: usize) {
        self.0.raw.reserve_exact(additional);
    }

    pub(crate) fn push(&mut self, binding: Binding<'a>) -> BindingId {
        self.0.push(binding)
    }
}

impl<'a> Deref for Bindings<'a> {
    type Target = IndexSlice<BindingId, Binding<'a>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Bindings<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'a> FromIterator<Binding<'a>> for Bindings<'a> {
    fn from_iter<T: IntoIterator<Item = Binding<'a>>>(iter: T) -> Self {
        Self(IndexVec::from_iter(iter))
    }
}

#[derive(Debug, Clone)]
pub struct Export<'a> {
    pub names: Box<[DunderAllName<'a>]>,
}

#[derive(Debug, Clone)]
pub struct Import<'a> {
    pub qualified_name: Box<QualifiedName<'a>>,
}

#[derive(Debug, Clone)]
pub struct FromImport<'a> {
    pub qualified_name: Box<QualifiedName<'a>>,
}

#[derive(Debug, Clone)]
pub struct SubmoduleImport<'a> {
    pub qualified_name: Box<QualifiedName<'a>>,
}

#[derive(Debug, Clone, is_macro::Is)]
pub enum BindingKind<'a> {
    Annotation,

    #[doc = " A binding for a function argument, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " def foo(x: int):"]
    #[doc = "     ..."]
    #[doc = " ```"]
    Argument,

    #[doc = " A binding for a named expression assignment, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " if (x := 1):"]
    #[doc = "     ..."]
    #[doc = " ```"]
    NamedExprAssignment,

    Assignment,

    TypeParam,

    #[doc = " A binding for a for-loop variable, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " for x in range(10):"]
    #[doc = "     ..."]
    #[doc = " ```"]
    LoopVar,

    #[doc = " A binding for a with statement variable, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " with open('foo.py') as x:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    WithItemVar,

    #[doc = " A binding for a global variable, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " def foo():"]
    #[doc = "     global x"]
    #[doc = " ```"]
    Global(Option<BindingId>),

    #[doc = " A binding for a nonlocal variable, like `x` in:"]
    #[doc = " ```python"]
    #[doc = " def foo():"]
    #[doc = "     nonlocal x"]
    #[doc = " ```"]
    Nonlocal(BindingId, ScopeId),

    Builtin,

    #[doc = " A binding for a class, like `Foo` in:"]
    #[doc = " ```python"]
    #[doc = " class Foo:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    ClassDefinition(ScopeId),

    #[doc = " A binding for a function, like `foo` in:"]
    #[doc = " ```python"]
    #[doc = " def foo():"]
    #[doc = "     ..."]
    #[doc = " ```"]
    FunctionDefinition(ScopeId),

    Export(Export<'a>),

    FutureImport,

    Import(Import<'a>),

    FromImport(FromImport<'a>),

    SubmoduleImport(SubmoduleImport<'a>),

    Deletion,

    BoundException,

    UnboundException(Option<BindingId>),

    #[doc = " A binding to `__class__` in the implicit closure created around every method in a class"]
    #[doc = " body, if any method refers to either `__class__` or `super`."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class C:"]
    #[doc = "     __class__  # NameError: name '__class__' is not defined"]
    #[doc = ""]
    #[doc = "     def f():"]
    #[doc = "         print(__class__)  # allowed"]
    #[doc = ""]
    #[doc = "     def g():"]
    #[doc = "         nonlocal __class__  # also allowed because the scope is *not* the function scope"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " See <https://docs.python.org/3/reference/datamodel.html#creating-the-class-object> for more"]
    #[doc = " details."]
    DunderClassCell,
}

bitflags! {
    #[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
    pub struct Exceptions: u8 {
        const NAME_ERROR = 1 << 0;
        const MODULE_NOT_FOUND_ERROR = 1 << 1;
        const IMPORT_ERROR = 1 << 2;
        const ATTRIBUTE_ERROR = 1 << 3;
    }
}

impl Exceptions {
    pub fn from_try_stmt(
        ast::StmtTry { handlers, .. }: &ast::StmtTry,
        semantic: &SemanticModel,
    ) -> Self {
        let mut handled_exceptions = Self::empty();
        for type_ in extract_handled_exceptions(handlers) {
            handled_exceptions |= match semantic.resolve_builtin_symbol(type_) {
                Some("NameError") => Self::NAME_ERROR,
                Some("ModuleNotFoundError") => Self::MODULE_NOT_FOUND_ERROR,
                Some("ImportError") => Self::IMPORT_ERROR,
                Some("AttributeError") => Self::ATTRIBUTE_ERROR,
                _ => continue,
            }
        }
        handled_exceptions
    }
}

pub trait Imported<'a> {
    fn qualified_name(&self) -> &QualifiedName<'a>;

    fn module_name(&self) -> &[&'a str];

    fn member_name(&self) -> Cow<'a, str>;

    fn source_name(&self) -> &[&'a str];
}

impl<'a> Imported<'a> for Import<'a> {
    fn qualified_name(&self) -> &QualifiedName<'a> {
        &self.qualified_name
    }

    fn module_name(&self) -> &[&'a str] {
        &self.qualified_name.segments()[..1]
    }

    fn member_name(&self) -> Cow<'a, str> {
        Cow::Owned(self.qualified_name().to_string())
    }

    fn source_name(&self) -> &[&'a str] {
        self.qualified_name.segments()
    }
}

impl<'a> Imported<'a> for SubmoduleImport<'a> {
    fn qualified_name(&self) -> &QualifiedName<'a> {
        &self.qualified_name
    }

    fn module_name(&self) -> &[&'a str] {
        &self.qualified_name.segments()[..1]
    }

    fn member_name(&self) -> Cow<'a, str> {
        Cow::Owned(self.qualified_name().to_string())
    }

    fn source_name(&self) -> &[&'a str] {
        self.qualified_name.segments()
    }
}

impl<'a> Imported<'a> for FromImport<'a> {
    fn qualified_name(&self) -> &QualifiedName<'a> {
        &self.qualified_name
    }

    fn module_name(&self) -> &[&'a str] {
        &self.qualified_name.segments()[..self.qualified_name.segments().len() - 1]
    }

    fn member_name(&self) -> Cow<'a, str> {
        Cow::Borrowed(self.qualified_name.segments()[self.qualified_name.segments().len() - 1])
    }

    fn source_name(&self) -> &[&'a str] {
        self.module_name()
    }
}

#[derive(Debug, Clone, is_macro::Is)]
pub enum AnyImport<'a, 'ast> {
    Import(&'a Import<'ast>),
    SubmoduleImport(&'a SubmoduleImport<'ast>),
    FromImport(&'a FromImport<'ast>),
}

impl<'ast> Imported<'ast> for AnyImport<'_, 'ast> {
    fn qualified_name(&self) -> &QualifiedName<'ast> {
        match self {
            Self::Import(import) => import.qualified_name(),
            Self::SubmoduleImport(import) => import.qualified_name(),
            Self::FromImport(import) => import.qualified_name(),
        }
    }

    fn module_name(&self) -> &[&'ast str] {
        match self {
            Self::Import(import) => import.module_name(),
            Self::SubmoduleImport(import) => import.module_name(),
            Self::FromImport(import) => import.module_name(),
        }
    }

    fn member_name(&self) -> Cow<'ast, str> {
        match self {
            Self::Import(import) => import.member_name(),
            Self::SubmoduleImport(import) => import.member_name(),
            Self::FromImport(import) => import.member_name(),
        }
    }

    fn source_name(&self) -> &[&'ast str] {
        match self {
            Self::Import(import) => import.source_name(),
            Self::SubmoduleImport(import) => import.source_name(),
            Self::FromImport(import) => import.source_name(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::BindingKind;

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn size() {
        assert!(std::mem::size_of::<BindingKind>() <= 24);
    }
}
