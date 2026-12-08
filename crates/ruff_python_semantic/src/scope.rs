use std::ops::{Deref, DerefMut};

use bitflags::bitflags;
use ruff_python_ast as ast;
use rustc_hash::FxHashMap;

use ruff_index::{Idx, IndexSlice, IndexVec, newtype_index};

use crate::binding::BindingId;
use crate::globals::GlobalsId;
use crate::star_import::StarImport;

#[derive(Debug)]
pub struct Scope<'a> {
    pub kind: ScopeKind<'a>,

    pub(crate) parent: Option<ScopeId>,

    star_imports: Vec<StarImport<'a>>,

    bindings: FxHashMap<&'a str, BindingId>,

    #[doc = " A map from binding ID to binding ID that it shadows."]
    #[doc = ""]
    #[doc = " For example:"]
    #[doc = " ```python"]
    #[doc = " def f():"]
    #[doc = "     x = 1"]
    #[doc = "     x = 2"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " In this case, the binding created by `x = 2` shadows the binding created by `x = 1`."]
    shadowed_bindings: FxHashMap<BindingId, BindingId>,

    globals_id: Option<GlobalsId>,

    flags: ScopeFlags,
}

impl<'a> Scope<'a> {
    fn global() -> Self {
        Scope {
            kind: ScopeKind::Module,
            parent: None,
            star_imports: Vec::default(),
            bindings: FxHashMap::default(),
            shadowed_bindings: FxHashMap::default(),
            globals_id: None,
            flags: ScopeFlags::empty(),
        }
    }

    fn local(kind: ScopeKind<'a>, parent: ScopeId) -> Self {
        Scope {
            kind,
            parent: Some(parent),
            star_imports: Vec::default(),
            bindings: FxHashMap::default(),
            shadowed_bindings: FxHashMap::default(),
            globals_id: None,
            flags: ScopeFlags::empty(),
        }
    }

    pub fn get(&self, name: &str) -> Option<BindingId> {
        self.bindings.get(name).copied()
    }

    pub fn add(&mut self, name: &'a str, id: BindingId) -> Option<BindingId> {
        if let Some(shadowed) = self.bindings.insert(name, id) {
            self.shadowed_bindings.insert(id, shadowed);
            Some(shadowed)
        } else {
            None
        }
    }

    pub(crate) fn reserve_bindings(&mut self, additional: usize) {
        self.bindings.reserve(additional);
    }

    pub fn has(&self, name: &str) -> bool {
        self.bindings.contains_key(name)
    }

    pub fn binding_ids(&self) -> impl Iterator<Item = BindingId> + '_ {
        self.bindings.values().copied()
    }

    pub fn bindings(&self) -> impl Iterator<Item = (&'a str, BindingId)> + '_ {
        self.bindings.iter().map(|(&name, &id)| (name, id))
    }

    pub fn get_all(&self, name: &str) -> impl Iterator<Item = BindingId> + '_ {
        std::iter::successors(self.bindings.get(name).copied(), |id| {
            self.shadowed_bindings.get(id).copied()
        })
    }

    pub fn all_bindings(&self) -> impl Iterator<Item = (&str, BindingId)> + '_ {
        self.bindings.iter().flat_map(|(&name, &id)| {
            std::iter::successors(Some(id), |id| self.shadowed_bindings.get(id).copied())
                .map(move |id| (name, id))
        })
    }

    pub fn shadowed_binding(&self, id: BindingId) -> Option<BindingId> {
        self.shadowed_bindings.get(&id).copied()
    }

    pub fn shadowed_bindings(&self, id: BindingId) -> impl Iterator<Item = BindingId> + '_ {
        std::iter::successors(Some(id), |id| self.shadowed_bindings.get(id).copied())
    }

    pub fn add_star_import(&mut self, import: StarImport<'a>) {
        self.star_imports.push(import);
    }

    pub fn uses_star_imports(&self) -> bool {
        !self.star_imports.is_empty()
    }

    pub(crate) fn set_globals_id(&mut self, globals: GlobalsId) {
        self.globals_id = Some(globals);
    }

    pub(crate) fn globals_id(&self) -> Option<GlobalsId> {
        self.globals_id
    }

    pub fn set_uses_locals(&mut self) {
        self.flags.insert(ScopeFlags::USES_LOCALS);
    }

    pub const fn uses_locals(&self) -> bool {
        self.flags.intersects(ScopeFlags::USES_LOCALS)
    }
}

bitflags! {
    #[doc = " Flags on a [`Scope`]."]
    #[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
    pub struct ScopeFlags: u8 {
        #[doc = " The scope uses locals (e.g., `locals()`)."]
        const USES_LOCALS = 1 << 0;
    }
}

#[derive(Clone, Copy, Debug, is_macro::Is)]
pub enum ScopeKind<'a> {
    Class(&'a ast::StmtClassDef),
    #[doc = " The implicit `__class__` scope surrounding a method which allows code in the"]
    #[doc = "  method to access `__class__` at runtime. The closure sits in between the class"]
    #[doc = "  scope and the function scope."]
    #[doc = ""]
    #[doc = " Parameter defaults in methods cannot access `__class__`:"]
    #[doc = ""]
    #[doc = " ```pycon"]
    #[doc = " >>> class Bar:"]
    #[doc = " ...     def method(self, x=__class__): ..."]
    #[doc = " ..."]
    #[doc = " Traceback (most recent call last):"]
    #[doc = " File \"<python-input-6>\", line 1, in <module>"]
    #[doc = "     class Bar:"]
    #[doc = "         def method(self, x=__class__): ..."]
    #[doc = " File \"<python-input-6>\", line 2, in Bar"]
    #[doc = "     def method(self, x=__class__): ..."]
    #[doc = "                     ^^^^^^^^^"]
    #[doc = " NameError: name '__class__' is not defined"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " However, type parameters in methods *can* access `__class__`:"]
    #[doc = ""]
    #[doc = " ```pycon"]
    #[doc = " >>> class Foo:"]
    #[doc = " ...     def bar[T: __class__](): ..."]
    #[doc = " ..."]
    #[doc = " >>> Foo.bar.__type_params__[0].__bound__"]
    #[doc = " <class '__main__.Foo'>"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Note that this is still not 100% accurate! At runtime, the implicit `__class__`"]
    #[doc = " closure is only added if the name `super` (has to be a name -- `builtins.super`"]
    #[doc = " and similar don't count!) or the name `__class__` is used in any method of the"]
    #[doc = " class. However, accurately emulating that would be both complex and probably"]
    #[doc = " quite expensive unless we moved to a double-traversal of each scope similar to"]
    #[doc = " ty. It would also only matter in extreme and unlikely edge cases. So we ignore"]
    #[doc = " that subtlety for now."]
    #[doc = ""]
    #[doc = " See <https://docs.python.org/3/reference/datamodel.html#creating-the-class-object>."]
    DunderClassCell,
    Function(&'a ast::StmtFunctionDef),
    Generator {
        kind: GeneratorKind,
        is_async: bool,
    },
    Module,
    Type,
    Lambda(&'a ast::ExprLambda),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratorKind {
    Generator,
    ListComprehension,
    DictComprehension,
    SetComprehension,
}

#[newtype_index]
pub struct ScopeId;

impl ScopeId {
    #[inline]
    pub const fn global() -> Self {
        ScopeId::from_u32(0)
    }

    pub const fn is_global(&self) -> bool {
        self.index() == 0
    }
}

#[derive(Debug)]
pub struct Scopes<'a>(IndexVec<ScopeId, Scope<'a>>);

impl<'a> Scopes<'a> {
    pub(crate) fn global(&self) -> &Scope<'a> {
        &self[ScopeId::global()]
    }

    pub(crate) fn global_mut(&mut self) -> &mut Scope<'a> {
        &mut self[ScopeId::global()]
    }

    pub(crate) fn push_scope(&mut self, kind: ScopeKind<'a>, parent: ScopeId) -> ScopeId {
        let next_id = ScopeId::new(self.0.len());
        self.0.push(Scope::local(kind, parent));
        next_id
    }

    pub fn ancestor_ids(&self, scope_id: ScopeId) -> impl Iterator<Item = ScopeId> + '_ {
        std::iter::successors(Some(scope_id), |&scope_id| self[scope_id].parent)
    }

    pub fn ancestors(&self, scope_id: ScopeId) -> impl Iterator<Item = &Scope<'a>> + '_ {
        std::iter::successors(Some(&self[scope_id]), |&scope| {
            scope.parent.map(|scope_id| &self[scope_id])
        })
    }
}

impl Default for Scopes<'_> {
    fn default() -> Self {
        Self(IndexVec::from_raw(vec![Scope::global()]))
    }
}

impl<'a> Deref for Scopes<'a> {
    type Target = IndexSlice<ScopeId, Scope<'a>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Scopes<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
