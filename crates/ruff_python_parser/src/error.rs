use std::fmt::{self, Display};

use ruff_python_ast::PythonVersion;
use ruff_python_ast::token::TokenKind;
use ruff_text_size::{Ranged, TextRange};

use crate::string::InterpolatedStringKind;

#[derive(Debug, PartialEq, Eq, Clone, get_size2::GetSize)]
pub struct ParseError {
    pub error: ParseErrorType,
    pub location: TextRange,
}

impl std::ops::Deref for ParseError {
    type Target = ParseErrorType;

    fn deref(&self) -> &Self::Target {
        &self.error
    }
}

impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} at byte range {:?}", self.error, self.location)
    }
}

impl From<LexicalError> for ParseError {
    fn from(error: LexicalError) -> Self {
        ParseError {
            location: error.location(),
            error: ParseErrorType::Lexical(error.into_error()),
        }
    }
}

impl Ranged for ParseError {
    fn range(&self) -> TextRange {
        self.location
    }
}

impl ParseError {
    pub fn error(self) -> ParseErrorType {
        self.error
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub enum InterpolatedStringErrorType {
    UnclosedLbrace,
    InvalidConversionFlag,
    SingleRbrace,
    UnterminatedString,
    UnterminatedTripleQuotedString,
    LambdaWithoutParentheses,
    ConversionFlagNotImmediatelyAfterExclamation,
    NewlineInFormatSpec,
}

impl std::fmt::Display for InterpolatedStringErrorType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::UnclosedLbrace => write!(f, "expecting `}}`"),
            Self::InvalidConversionFlag => write!(f, "invalid conversion character"),
            Self::SingleRbrace => write!(f, "single `}}` is not allowed"),
            Self::UnterminatedString => write!(f, "unterminated string"),
            Self::UnterminatedTripleQuotedString => write!(f, "unterminated triple-quoted string"),
            Self::LambdaWithoutParentheses => {
                write!(f, "lambda expressions are not allowed without parentheses")
            }
            Self::ConversionFlagNotImmediatelyAfterExclamation => write!(
                f,
                "conversion type must come right after the exclamation mark"
            ),
            Self::NewlineInFormatSpec => {
                write!(
                    f,
                    "newlines are not allowed in format specifiers when using single quotes"
                )
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, get_size2::GetSize)]
pub enum ParseErrorType {
    OtherError(String),

    StringAnnotationError(&'static str),

    EmptySlice,
    EmptyGlobalNames,
    EmptyNonlocalNames,
    EmptyDeleteTargets,
    EmptyImportNames,
    EmptyTypeParams,

    UnparenthesizedNamedExpression,
    UnparenthesizedTupleExpression,
    UnparenthesizedGeneratorExpression,

    InvalidLambdaExpressionUsage,
    InvalidYieldExpressionUsage,
    InvalidStarredExpressionUsage,
    InvalidStarPatternUsage,
    InvalidMatchPatternTarget,

    ParamAfterVarKeywordParam,
    NonDefaultParamAfterDefaultParam,
    VarParameterWithDefault,

    InvalidAssignmentTarget,
    InvalidNamedAssignmentTarget,
    InvalidAnnotatedAssignmentTarget,
    InvalidAugmentedAssignmentTarget,
    InvalidDeleteTarget,

    PositionalAfterKeywordArgument,
    PositionalAfterKeywordUnpacking,
    InvalidArgumentUnpackingOrder,
    IterableUnpackingInComprehension,

    SimpleStatementsOnSameLine,
    SimpleAndCompoundStatementOnSameLine,

    ExpectedKeywordParam,
    ExpectedRealNumber,
    ExpectedImaginaryNumber,
    ExpectedExpression,
    ExpectedToken {
        expected: TokenKind,
        found: TokenKind,
    },

    UnexpectedIndentation,
    UnexpectedTokenAfterAsync(TokenKind),
    UnexpectedIpythonEscapeCommand,
    UnexpectedExpressionToken,

    FStringError(InterpolatedStringErrorType),
    TStringError(InterpolatedStringErrorType),
    Lexical(LexicalErrorType),
}

impl ParseErrorType {
    pub(crate) fn from_interpolated_string_error(
        error: InterpolatedStringErrorType,
        string_kind: InterpolatedStringKind,
    ) -> Self {
        match string_kind {
            InterpolatedStringKind::FString => Self::FStringError(error),
            InterpolatedStringKind::TString => Self::TStringError(error),
        }
    }
}

impl std::error::Error for ParseErrorType {}

impl std::fmt::Display for ParseErrorType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ParseErrorType::OtherError(msg) => f.write_str(msg),
            ParseErrorType::StringAnnotationError(msg) => f.write_str(msg),
            ParseErrorType::ExpectedToken { found, expected } => {
                write!(f, "Expected {expected}, found {found}")
            }
            ParseErrorType::Lexical(lex_error) => write!(f, "{lex_error}"),
            ParseErrorType::SimpleStatementsOnSameLine => {
                f.write_str("Simple statements must be separated by newlines or semicolons")
            }
            ParseErrorType::SimpleAndCompoundStatementOnSameLine => f.write_str(
                "Compound statements are not allowed on the same line as simple statements",
            ),
            ParseErrorType::UnexpectedTokenAfterAsync(kind) => {
                write!(
                    f,
                    "Expected `def`, `with` or `for` to follow `async`, found {kind}",
                )
            }
            ParseErrorType::InvalidArgumentUnpackingOrder => {
                f.write_str("Iterable argument unpacking cannot follow keyword argument unpacking")
            }
            ParseErrorType::IterableUnpackingInComprehension => {
                f.write_str("Iterable unpacking cannot be used in a comprehension")
            }
            ParseErrorType::UnparenthesizedNamedExpression => {
                f.write_str("Unparenthesized named expression cannot be used here")
            }
            ParseErrorType::UnparenthesizedTupleExpression => {
                f.write_str("Unparenthesized tuple expression cannot be used here")
            }
            ParseErrorType::UnparenthesizedGeneratorExpression => {
                f.write_str("Unparenthesized generator expression cannot be used here")
            }
            ParseErrorType::InvalidYieldExpressionUsage => {
                f.write_str("Yield expression cannot be used here")
            }
            ParseErrorType::InvalidLambdaExpressionUsage => {
                f.write_str("Lambda expression cannot be used here")
            }
            ParseErrorType::InvalidStarredExpressionUsage => {
                f.write_str("Starred expression cannot be used here")
            }
            ParseErrorType::PositionalAfterKeywordArgument => {
                f.write_str("Positional argument cannot follow keyword argument")
            }
            ParseErrorType::PositionalAfterKeywordUnpacking => {
                f.write_str("Positional argument cannot follow keyword argument unpacking")
            }
            ParseErrorType::EmptySlice => f.write_str("Expected index or slice expression"),
            ParseErrorType::EmptyGlobalNames => {
                f.write_str("Global statement must have at least one name")
            }
            ParseErrorType::EmptyNonlocalNames => {
                f.write_str("Nonlocal statement must have at least one name")
            }
            ParseErrorType::EmptyDeleteTargets => {
                f.write_str("Delete statement must have at least one target")
            }
            ParseErrorType::EmptyImportNames => {
                f.write_str("Expected one or more symbol names after import")
            }
            ParseErrorType::EmptyTypeParams => f.write_str("Type parameter list cannot be empty"),
            ParseErrorType::ParamAfterVarKeywordParam => {
                f.write_str("Parameter cannot follow var-keyword parameter")
            }
            ParseErrorType::NonDefaultParamAfterDefaultParam => {
                f.write_str("Parameter without a default cannot follow a parameter with a default")
            }
            ParseErrorType::ExpectedKeywordParam => {
                f.write_str("Expected one or more keyword parameter after `*` separator")
            }
            ParseErrorType::VarParameterWithDefault => {
                f.write_str("Parameter with `*` or `**` cannot have default value")
            }
            ParseErrorType::InvalidStarPatternUsage => {
                f.write_str("Star pattern cannot be used here")
            }
            ParseErrorType::InvalidMatchPatternTarget => f.write_str("cannot use '_' as a target"),
            ParseErrorType::ExpectedRealNumber => {
                f.write_str("Expected a real number in complex literal pattern")
            }
            ParseErrorType::ExpectedImaginaryNumber => {
                f.write_str("Expected an imaginary number in complex literal pattern")
            }
            ParseErrorType::ExpectedExpression => f.write_str("Expected an expression"),
            ParseErrorType::UnexpectedIndentation => f.write_str("Unexpected indentation"),
            ParseErrorType::InvalidAssignmentTarget => f.write_str("Invalid assignment target"),
            ParseErrorType::InvalidAnnotatedAssignmentTarget => {
                f.write_str("Invalid annotated assignment target")
            }
            ParseErrorType::InvalidNamedAssignmentTarget => {
                f.write_str("Assignment expression target must be an identifier")
            }
            ParseErrorType::InvalidAugmentedAssignmentTarget => {
                f.write_str("Invalid augmented assignment target")
            }
            ParseErrorType::InvalidDeleteTarget => f.write_str("Invalid delete target"),
            ParseErrorType::UnexpectedIpythonEscapeCommand => {
                f.write_str("IPython escape commands are only allowed in `Mode::Ipython`")
            }
            ParseErrorType::FStringError(fstring_error) => {
                write!(f, "f-string: {fstring_error}")
            }
            ParseErrorType::TStringError(tstring_error) => {
                write!(f, "t-string: {tstring_error}")
            }
            ParseErrorType::UnexpectedExpressionToken => {
                write!(f, "Unexpected token at the end of an expression")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LexicalError {
    error: LexicalErrorType,
    location: TextRange,
}

impl LexicalError {
    pub fn new(error: LexicalErrorType, location: TextRange) -> Self {
        Self { error, location }
    }

    pub fn error(&self) -> &LexicalErrorType {
        &self.error
    }

    pub fn into_error(self) -> LexicalErrorType {
        self.error
    }

    pub fn location(&self) -> TextRange {
        self.location
    }
}

impl std::ops::Deref for LexicalError {
    type Target = LexicalErrorType;

    fn deref(&self) -> &Self::Target {
        self.error()
    }
}

impl std::error::Error for LexicalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

impl std::fmt::Display for LexicalError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{} at byte offset {}",
            self.error(),
            u32::from(self.location().start())
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub enum LexicalErrorType {
    #[doc(hidden)]
    StringError,
    UnclosedStringError,
    UnicodeError,
    MissingUnicodeLbrace,
    MissingUnicodeRbrace,
    IndentationError,
    UnrecognizedToken { tok: char },
    FStringError(InterpolatedStringErrorType),
    TStringError(InterpolatedStringErrorType),
    InvalidByteLiteral,
    LineContinuationError,
    Eof,
    OtherError(Box<str>),
}

impl std::error::Error for LexicalErrorType {}

impl LexicalErrorType {
    pub(crate) fn from_interpolated_string_error(
        error: InterpolatedStringErrorType,
        string_kind: InterpolatedStringKind,
    ) -> Self {
        match string_kind {
            InterpolatedStringKind::FString => Self::FStringError(error),
            InterpolatedStringKind::TString => Self::TStringError(error),
        }
    }
}

impl std::fmt::Display for LexicalErrorType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::StringError => write!(f, "Got unexpected string"),
            Self::FStringError(error) => write!(f, "f-string: {error}"),
            Self::TStringError(error) => write!(f, "t-string: {error}"),
            Self::InvalidByteLiteral => {
                write!(f, "bytes can only contain ASCII literal characters")
            }
            Self::UnicodeError => write!(f, "Got unexpected unicode"),
            Self::IndentationError => {
                write!(f, "unindent does not match any outer indentation level")
            }
            Self::UnrecognizedToken { tok } => {
                write!(f, "Got unexpected token {tok}")
            }
            Self::LineContinuationError => {
                write!(f, "Expected a newline after line continuation character")
            }
            Self::Eof => write!(f, "unexpected EOF while parsing"),
            Self::OtherError(msg) => write!(f, "{msg}"),
            Self::UnclosedStringError => {
                write!(f, "missing closing quote in string literal")
            }
            Self::MissingUnicodeLbrace => {
                write!(f, "Missing `{{` in Unicode escape sequence")
            }
            Self::MissingUnicodeRbrace => {
                write!(f, "Missing `}}` in Unicode escape sequence")
            }
        }
    }
}

#[derive(Debug, PartialEq, Clone, get_size2::GetSize)]
pub struct UnsupportedSyntaxError {
    pub kind: UnsupportedSyntaxErrorKind,
    pub range: TextRange,
    pub target_version: PythonVersion,
}

impl Ranged for UnsupportedSyntaxError {
    fn range(&self) -> TextRange {
        self.range
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, get_size2::GetSize)]
pub enum StarTupleKind {
    Return,
    Yield,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, get_size2::GetSize)]
pub enum FStringKind {
    Backslash,
    Comment,
    LineBreak,
    NestedQuote,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, get_size2::GetSize)]
pub enum ComprehensionUnpackingKind {
    IterableInList,
    IterableInSet,
    IterableInGenerator,
    DictInDict,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, get_size2::GetSize)]
pub enum UnparenthesizedNamedExprKind {
    SequenceIndex,
    SetLiteral,
    SetComprehension,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, get_size2::GetSize)]
pub enum UnsupportedSyntaxErrorKind {
    Match,
    Walrus,
    ExceptStar,
    UnparenthesizedNamedExpr(UnparenthesizedNamedExprKind),

    ParenthesizedKeywordArgumentName,

    #[doc = " Represents the use of unparenthesized tuple unpacking in a `return` statement or `yield`"]
    #[doc = " expression before Python 3.8."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " Before Python 3.8, this syntax was allowed:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " rest = (4, 5, 6)"]
    #[doc = ""]
    #[doc = " def f():"]
    #[doc = "     t = 1, 2, 3, *rest"]
    #[doc = "     return t"]
    #[doc = ""]
    #[doc = " def g():"]
    #[doc = "     t = 1, 2, 3, *rest"]
    #[doc = "     yield t"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " But this was not:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " rest = (4, 5, 6)"]
    #[doc = ""]
    #[doc = " def f():"]
    #[doc = "     return 1, 2, 3, *rest"]
    #[doc = ""]
    #[doc = " def g():"]
    #[doc = "     yield 1, 2, 3, *rest"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Instead, parentheses were required in the `return` and `yield` cases:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " rest = (4, 5, 6)"]
    #[doc = ""]
    #[doc = " def f():"]
    #[doc = "     return (1, 2, 3, *rest)"]
    #[doc = ""]
    #[doc = " def g():"]
    #[doc = "     yield (1, 2, 3, *rest)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This was reported in [BPO 32117] and updated in Python 3.8 to allow the unparenthesized"]
    #[doc = " form."]
    #[doc = ""]
    #[doc = " [BPO 32117]: https://github.com/python/cpython/issues/76298"]
    StarTuple(StarTupleKind),

    RelaxedDecorator(RelaxedDecoratorError),

    #[doc = " Represents the use of a [PEP 570] positional-only parameter before Python 3.8."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " Python 3.8 added the `/` syntax for marking preceding parameters as positional-only:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def foo(a, b, /, c): ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This means `a` and `b` in this case can only be provided by position, not by name. In other"]
    #[doc = " words, this code results in a `TypeError` at runtime:"]
    #[doc = ""]
    #[doc = " ```pycon"]
    #[doc = " >>> def foo(a, b, /, c): ..."]
    #[doc = " ..."]
    #[doc = " >>> foo(a=1, b=2, c=3)"]
    #[doc = " Traceback (most recent call last):"]
    #[doc = "   File \"<python-input-3>\", line 1, in <module>"]
    #[doc = "     foo(a=1, b=2, c=3)"]
    #[doc = "     ~~~^^^^^^^^^^^^^^^"]
    #[doc = " TypeError: foo() got some positional-only arguments passed as keyword arguments: 'a, b'"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [PEP 570]: https://peps.python.org/pep-0570/"]
    PositionalOnlyParameter,

    TypeParameterList,
    LazyImportStatement,
    TypeAliasStatement,
    TypeParamDefault,

    #[doc = " Represents the use of a [PEP 701] f-string before Python 3.12."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " As described in the PEP, each of these cases were invalid before Python 3.12:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " # nested quotes"]
    #[doc = " f'Magic wand: { bag['wand'] }'"]
    #[doc = ""]
    #[doc = " # escape characters"]
    #[doc = " f\"{'\\n'.join(a)}\""]
    #[doc = ""]
    #[doc = " # comments"]
    #[doc = " f'''A complex trick: {"]
    #[doc = "     bag['bag']  # recursive bags!"]
    #[doc = " }'''"]
    #[doc = ""]
    #[doc = " # line breaks in a non-triple-quoted replacement field"]
    #[doc = " f\"{"]
    #[doc = "     1"]
    #[doc = " }\""]
    #[doc = ""]
    #[doc = " # arbitrary nesting"]
    #[doc = " f\"{f\"{f\"{f\"{f\"{f\"{1+1}\"}\"}\"}\"}\"}\""]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " These restrictions were lifted in Python 3.12, meaning that all of these examples are now"]
    #[doc = " valid."]
    #[doc = ""]
    #[doc = " [PEP 701]: https://peps.python.org/pep-0701/"]
    Pep701FString(FStringKind),

    #[doc = " Represents the use of a parenthesized `with` item before Python 3.9."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " As described in [BPO 12782], `with` uses like this were not allowed on Python 3.8:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with (open(\"a_really_long_foo\") as foo,"]
    #[doc = "       open(\"a_really_long_bar\") as bar):"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " because parentheses were not allowed within the `with` statement itself (see [this comment]"]
    #[doc = " in particular). However, parenthesized expressions were still allowed, including the cases"]
    #[doc = " below, so the issue can be pretty subtle and relates specifically to parenthesized items"]
    #[doc = " with `as` bindings."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with (foo, bar): ...  # okay"]
    #[doc = " with ("]
    #[doc = "   open('foo.txt')) as foo: ...  # also okay"]
    #[doc = " with ("]
    #[doc = "   foo,"]
    #[doc = "   bar,"]
    #[doc = "   baz,"]
    #[doc = " ): ...  # also okay, just a tuple"]
    #[doc = " with ("]
    #[doc = "   foo,"]
    #[doc = "   bar,"]
    #[doc = "   baz,"]
    #[doc = " ) as tup: ...  # also okay, binding the tuple"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This restriction was lifted in 3.9 but formally included in the [release notes] for 3.10."]
    #[doc = ""]
    #[doc = " [BPO 12782]: https://github.com/python/cpython/issues/56991"]
    #[doc = " [this comment]: https://github.com/python/cpython/issues/56991#issuecomment-1093555141"]
    #[doc = " [release notes]: https://docs.python.org/3/whatsnew/3.10.html#summary-release-highlights"]
    ParenthesizedContextManager,

    StarExpressionInIndex,

    StarAnnotation,

    UnpackingInComprehension(ComprehensionUnpackingKind),

    UnparenthesizedUnpackInFor,
    #[doc = " Represents the use of multiple exception names in an except clause without an `as` binding, before Python 3.14."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = " Before Python 3.14, catching multiple exceptions required"]
    #[doc = " parentheses like so:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " try:"]
    #[doc = "     ..."]
    #[doc = " except (ExceptionA, ExceptionB, ExceptionC):"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Starting with Python 3.14, thanks to [PEP 758], it was permitted"]
    #[doc = " to omit the parentheses:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " try:"]
    #[doc = "     ..."]
    #[doc = " except ExceptionA, ExceptionB, ExceptionC:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " However, parentheses are still required in the presence of an `as`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " try:"]
    #[doc = "     ..."]
    #[doc = " except (ExceptionA, ExceptionB, ExceptionC) as e:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = ""]
    #[doc = " [PEP 758]: https://peps.python.org/pep-0758/"]
    UnparenthesizedExceptionTypes,
    TemplateStrings,

    #[doc = " Represents the use of a unary plus in a `match` literal pattern before Python 3.15."]
    #[doc = ""]
    #[doc = " Before 3.15, unary minus was allowed but not plus:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " match foo:"]
    #[doc = "     case -1: ...  # okay"]
    #[doc = "     case +1: ...  # error before 3.15"]
    #[doc = " ```"]
    UnaryPlusMatchPattern,
}

impl Display for UnsupportedSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            UnsupportedSyntaxErrorKind::Match => "Cannot use `match` statement",
            UnsupportedSyntaxErrorKind::Walrus => "Cannot use named assignment expression (`:=`)",
            UnsupportedSyntaxErrorKind::ExceptStar => "Cannot use `except*`",
            UnsupportedSyntaxErrorKind::UnparenthesizedNamedExpr(
                UnparenthesizedNamedExprKind::SequenceIndex,
            ) => "Cannot use unparenthesized assignment expression in a sequence index",
            UnsupportedSyntaxErrorKind::UnparenthesizedNamedExpr(
                UnparenthesizedNamedExprKind::SetLiteral,
            ) => "Cannot use unparenthesized assignment expression as an element in a set literal",
            UnsupportedSyntaxErrorKind::UnparenthesizedNamedExpr(
                UnparenthesizedNamedExprKind::SetComprehension,
            ) => {
                "Cannot use unparenthesized assignment expression as an element in a set comprehension"
            }
            UnsupportedSyntaxErrorKind::ParenthesizedKeywordArgumentName => {
                "Cannot use parenthesized keyword argument name"
            }
            UnsupportedSyntaxErrorKind::StarTuple(StarTupleKind::Return) => {
                "Cannot use iterable unpacking in return statements"
            }
            UnsupportedSyntaxErrorKind::StarTuple(StarTupleKind::Yield) => {
                "Cannot use iterable unpacking in yield expressions"
            }
            UnsupportedSyntaxErrorKind::RelaxedDecorator(relaxed_decorator_error) => {
                return match relaxed_decorator_error {
                    RelaxedDecoratorError::CallExpression => {
                        write!(
                            f,
                            "Cannot use a call expression in a decorator on Python {} \
                            unless it is the top-level expression or it occurs \
                            in the argument list of a top-level call expression \
                            (relaxed decorator syntax was {changed})",
                            self.target_version,
                            changed = self.kind.changed_version(),
                        )
                    }
                    RelaxedDecoratorError::Other(description) => write!(
                        f,
                        "Cannot use {description} outside function call arguments in a decorator on Python {} \
                        (syntax was {changed})",
                        self.target_version,
                        changed = self.kind.changed_version(),
                    ),
                };
            }
            UnsupportedSyntaxErrorKind::PositionalOnlyParameter => {
                "Cannot use positional-only parameter separator"
            }
            UnsupportedSyntaxErrorKind::TypeParameterList => "Cannot use type parameter lists",
            UnsupportedSyntaxErrorKind::LazyImportStatement => "Cannot use `lazy` import statement",
            UnsupportedSyntaxErrorKind::TypeAliasStatement => "Cannot use `type` alias statement",
            UnsupportedSyntaxErrorKind::TypeParamDefault => {
                "Cannot set default type for a type parameter"
            }
            UnsupportedSyntaxErrorKind::Pep701FString(FStringKind::Backslash) => {
                "Cannot use an escape sequence (backslash) in f-strings"
            }
            UnsupportedSyntaxErrorKind::Pep701FString(FStringKind::Comment) => {
                "Cannot use comments in f-strings"
            }
            UnsupportedSyntaxErrorKind::Pep701FString(FStringKind::LineBreak) => {
                "Cannot use line breaks in non-triple-quoted f-string replacement fields"
            }
            UnsupportedSyntaxErrorKind::Pep701FString(FStringKind::NestedQuote) => {
                "Cannot reuse outer quote character in f-strings"
            }
            UnsupportedSyntaxErrorKind::ParenthesizedContextManager => {
                "Cannot use parentheses within a `with` statement"
            }
            UnsupportedSyntaxErrorKind::StarExpressionInIndex => {
                "Cannot use star expression in index"
            }
            UnsupportedSyntaxErrorKind::StarAnnotation => "Cannot use star annotation",
            UnsupportedSyntaxErrorKind::UnpackingInComprehension(
                ComprehensionUnpackingKind::IterableInList,
            ) => "Cannot use iterable unpacking in a list comprehension",
            UnsupportedSyntaxErrorKind::UnpackingInComprehension(
                ComprehensionUnpackingKind::IterableInSet,
            ) => "Cannot use iterable unpacking in a set comprehension",
            UnsupportedSyntaxErrorKind::UnpackingInComprehension(
                ComprehensionUnpackingKind::IterableInGenerator,
            ) => "Cannot use iterable unpacking in a generator expression",
            UnsupportedSyntaxErrorKind::UnpackingInComprehension(
                ComprehensionUnpackingKind::DictInDict,
            ) => "Cannot use dictionary unpacking in a dict comprehension",
            UnsupportedSyntaxErrorKind::UnparenthesizedUnpackInFor => {
                "Cannot use iterable unpacking in `for` statements"
            }
            UnsupportedSyntaxErrorKind::UnparenthesizedExceptionTypes => {
                "Multiple exception types must be parenthesized"
            }
            UnsupportedSyntaxErrorKind::TemplateStrings => "Cannot use t-strings",
            UnsupportedSyntaxErrorKind::UnaryPlusMatchPattern => {
                "Unary '+' is not allowed in a literal pattern"
            }
        };

        write!(
            f,
            "{kind} on Python {} (syntax was {changed})",
            self.target_version,
            changed = self.kind.changed_version(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum RelaxedDecoratorError {
    CallExpression,
    Other(&'static str),
}

enum Change {
    Added(PythonVersion),
    Removed(PythonVersion),
}

impl Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::Added(version) => write!(f, "added in Python {version}"),
            Change::Removed(version) => write!(f, "removed in Python {version}"),
        }
    }
}

impl UnsupportedSyntaxErrorKind {
    const fn changed_version(self) -> Change {
        match self {
            UnsupportedSyntaxErrorKind::Match => Change::Added(PythonVersion::PY310),
            UnsupportedSyntaxErrorKind::Walrus => Change::Added(PythonVersion::PY38),
            UnsupportedSyntaxErrorKind::ExceptStar => Change::Added(PythonVersion::PY311),
            UnsupportedSyntaxErrorKind::UnparenthesizedNamedExpr(_) => {
                Change::Added(PythonVersion::PY39)
            }
            UnsupportedSyntaxErrorKind::StarTuple(_) => Change::Added(PythonVersion::PY38),
            UnsupportedSyntaxErrorKind::RelaxedDecorator { .. } => {
                Change::Added(PythonVersion::PY39)
            }
            UnsupportedSyntaxErrorKind::PositionalOnlyParameter => {
                Change::Added(PythonVersion::PY38)
            }
            UnsupportedSyntaxErrorKind::ParenthesizedKeywordArgumentName => {
                Change::Removed(PythonVersion::PY38)
            }
            UnsupportedSyntaxErrorKind::TypeParameterList => Change::Added(PythonVersion::PY312),
            UnsupportedSyntaxErrorKind::LazyImportStatement => Change::Added(PythonVersion::PY315),
            UnsupportedSyntaxErrorKind::TypeAliasStatement => Change::Added(PythonVersion::PY312),
            UnsupportedSyntaxErrorKind::TypeParamDefault => Change::Added(PythonVersion::PY313),
            UnsupportedSyntaxErrorKind::Pep701FString(_) => Change::Added(PythonVersion::PY312),
            UnsupportedSyntaxErrorKind::ParenthesizedContextManager => {
                Change::Added(PythonVersion::PY39)
            }
            UnsupportedSyntaxErrorKind::StarExpressionInIndex => {
                Change::Added(PythonVersion::PY311)
            }
            UnsupportedSyntaxErrorKind::StarAnnotation => Change::Added(PythonVersion::PY311),
            UnsupportedSyntaxErrorKind::UnpackingInComprehension(_) => {
                Change::Added(PythonVersion::PY315)
            }
            UnsupportedSyntaxErrorKind::UnparenthesizedUnpackInFor => {
                Change::Added(PythonVersion::PY39)
            }
            UnsupportedSyntaxErrorKind::UnparenthesizedExceptionTypes => {
                Change::Added(PythonVersion::PY314)
            }
            UnsupportedSyntaxErrorKind::TemplateStrings => Change::Added(PythonVersion::PY314),
            UnsupportedSyntaxErrorKind::UnaryPlusMatchPattern => {
                Change::Added(PythonVersion::PY315)
            }
        }
    }

    pub(crate) fn is_unsupported(self, target_version: PythonVersion) -> bool {
        match self.changed_version() {
            Change::Added(version) => target_version < version,
            Change::Removed(version) => target_version >= version,
        }
    }

    pub(crate) fn is_supported(self, target_version: PythonVersion) -> bool {
        !self.is_unsupported(target_version)
    }
}

#[cfg(target_pointer_width = "64")]
mod sizes {
    use crate::error::{LexicalError, LexicalErrorType};
    use static_assertions::assert_eq_size;

    assert_eq_size!(LexicalErrorType, [u8; 24]);
    assert_eq_size!(LexicalError, [u8; 32]);
}
