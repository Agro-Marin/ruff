use crate::ast_node_ref::AstNodeRef;
use crate::db::Db;
use crate::scope::ScopeId;
use crate::{Program, ProgramFile};
use ruff_db::PythonFile;
use ruff_db::files::File;
use ruff_python_ast as ast;
use salsa;

#[doc = " Whether evaluation produces a result object or chooses a control-flow path."]
#[doc = ""]
#[doc = " The semantic-index builder uses this context when creating reachability predicates. The"]
#[doc = " redundant-condition checker uses it to choose between short-circuit analysis and testing"]
#[doc = " the resulting value type."]
#[doc = ""]
#[doc = " In `Value` context, the enclosing code receives the expression's result object. For example,"]
#[doc = " `result = x and y` produces `x` if `x` is falsy, or `y` otherwise. This also applies to expressions"]
#[doc = " that return `bool`: the comparison in `result = x > 0` has value context."]
#[doc = ""]
#[doc = " In `Condition` context, the enclosing code only needs to know which branch to take. For example,"]
#[doc = " CPython evaluates `if x and y` by testing `x` and, only if `x` is truthy, testing `y`. If `x` tests"]
#[doc = " falsy, that one truthiness check is enough to skip the body: `x` is not tested again as the"]
#[doc = " result of `x and y`."]
#[doc = ""]
#[doc = " This distinction matters when an operand's `__bool__` can change between calls:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " if x and False:      # A falsy x skips the body; a truthy x reaches False."]
#[doc = "     ...              # Unreachable in either case."]
#[doc = " saved = x and False  # Can produce x after checking that it is falsy."]
#[doc = " if saved:            # Can call x.__bool__ again, which may now return True."]
#[doc = "     ...              # Reachable."]
#[doc = " ```"]
#[doc = ""]
#[doc = " Chained comparisons have the same distinction. Consider a class whose comparison method has"]
#[doc = " an `object` return type:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " from typing_extensions import reveal_type"]
#[doc = ""]
#[doc = ""]
#[doc = " class Comparable:"]
#[doc = "     def __lt__(self, other: int) -> object: ..."]
#[doc = ""]
#[doc = ""]
#[doc = " def check(value: Comparable):"]
#[doc = "     reveal_type(value < 1 < 0)  # revealed: ~AlwaysTruthy"]
#[doc = ""]
#[doc = "     if value < 1 < 0:  # error: [redundant-condition-strict] \"always false\""]
#[doc = "         pass"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Outside the context of an `if` test, the revealed type of the condition here is `~AlwaysTruthy`:"]
#[doc = " in other words, ty knows that this expression is not *always true*, but cannot guarantee that it is"]
#[doc = " definitely *always false*. It could be an object that is sometimes true and sometimes false -- for"]
#[doc = " example, a `list` (which is falsy when it is empty, and truthy otherwise)."]
#[doc = ""]
#[doc = " Nonetheless, when `value < 1 < 0` is used directly as a condition, ty knows that the condition will"]
#[doc = " always be falsy and the `if` branch will never be taken. Python tests the truthiness of the object"]
#[doc = " returned by `Comparable.__lt__` once: if it is falsy, the condition fails immediately. If it is"]
#[doc = " truthy, Python evaluates `1 < 0`, which is false. There is no second truthiness test of the object"]
#[doc = " returned by `__lt__`."]
#[doc = ""]
#[doc = " If the chained comparison is saved as a variable first, its value can be the object returned by"]
#[doc = " `__lt__`, if that object was falsy when first tested. The `if result` statement then tests that"]
#[doc = " object's truthiness again. A user-defined `__bool__` method can return a different result on that"]
#[doc = " second call, so ty cannot guarantee that the saved value is still falsy, and no diagnostic is"]
#[doc = " emitted:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " def check_saved(value: Comparable):"]
#[doc = "     result = value < 1 < 0"]
#[doc = "     if result:  # no diagnostic"]
#[doc = "         pass"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The context propagates through `and`, `or`, `not`, and the branches of conditional expressions."]
#[doc = " Condition context does not propagate through calls or assignment expressions: in"]
#[doc = " `if f(x and False)`, the call's result controls the branch, but its argument is evaluated in"]
#[doc = " value context."]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize)]
pub enum ExpressionContext {
    Value,
    Condition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum ExpressionKind {
    Normal,
    Predicate {
        context: ExpressionContext,
        in_loop: bool,
    },
    Callee,
    TypeExpression,
}

#[salsa::tracked(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct Expression<'db> {
    #[returns(copy)]
    pub scope_id: ScopeId<'db>,

    #[no_eq]
    #[tracked]
    #[returns(ref)]
    pub node_ref: AstNodeRef<ast::Expr>,

    #[no_eq]
    #[tracked]
    #[returns(clone)]
    pub assigned_to: Option<AstNodeRef<ast::StmtAssign>>,

    #[returns(copy)]
    pub kind: ExpressionKind,
}

impl get_size2::GetSize for Expression<'_> {}

impl<'db> Expression<'db> {
    pub fn scope(self, db: &'db dyn Db) -> ScopeId<'db> {
        self.scope_id(db)
    }

    pub fn file(self, db: &'db dyn Db) -> File {
        self.scope_id(db).file(db)
    }

    pub fn python_file(self, db: &'db dyn Db) -> PythonFile<'db> {
        self.scope_id(db).python_file(db)
    }

    pub fn program_file(self, db: &'db dyn Db) -> ProgramFile<'db> {
        self.scope_id(db).program_file(db)
    }

    pub fn program(self, db: &'db dyn Db) -> Program<'db> {
        self.scope_id(db).program(db)
    }
}
