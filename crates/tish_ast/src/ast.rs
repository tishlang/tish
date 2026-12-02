//! Abstract syntax tree for Tish.

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Span {
    pub start: (usize, usize), // line, col
    pub end: (usize, usize),
}

/// Type annotation for variables, parameters, and return types.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeAnnotation {
    /// Primitive types and type-name references: `number`, `string`, `MyAlias`. The span locates
    /// the name token in source so type-alias rename / find-references can edit every `: T` use
    /// (synthesized types — monomorphized generics, builtins, postfix `?` null — use a zero span
    /// and never match a user alias). Per AST convention, spans participate in PartialEq.
    Simple(Arc<str>, Span),
    /// Array type: T[]
    Array(Box<TypeAnnotation>),
    /// Object type: { key: Type, ... }
    Object(Vec<(Arc<str>, TypeAnnotation)>),
    /// Function type: (T1, T2) => R
    Function {
        params: Vec<TypeAnnotation>,
        returns: Box<TypeAnnotation>,
    },
    /// Union type: T1 | T2
    Union(Vec<TypeAnnotation>),
    /// Tuple type: [T1, T2, ...]
    Tuple(Vec<TypeAnnotation>),
    /// Literal type: "foo" | 42 | true (a value used as a type)
    Literal(TypeLiteral),
    /// Intersection type: T1 & T2 (e.g. `interface X extends Y { … }` → `Y & { … }`)
    Intersection(Vec<TypeAnnotation>),
    /// A generic reference whose arguments the compiler does not use: `Promise<string>`,
    /// `Map<string, number>`, `Record<string, T>`. Codegen and the checker treat it as the bare
    /// `Simple(name)` (see [`TypeAnnotation::erased`]); it keeps the arguments so the `.d.ts`
    /// emitter and the formatter can write them back. (`Array<T>` is `Array(T)`, and a ref to a
    /// known generic alias is monomorphized to a concrete alias instead.)
    /// Boxed so the variant does not grow every `TypeAnnotation` (and the AST nodes holding one):
    /// the parser's deep-nesting guard depends on small frames.
    Generic(Box<GenericRef>),
}

/// The name and arguments of a [`TypeAnnotation::Generic`] reference.
#[derive(Debug, Clone, PartialEq)]
pub struct GenericRef {
    pub name: Arc<str>,
    pub args: Vec<TypeAnnotation>,
    pub span: Span,
}

impl TypeAnnotation {
    /// The type with a top-level [`TypeAnnotation::Generic`]'s arguments erased (`Promise<T>` ->
    /// `Promise`), which is how every consumer but `.d.ts` / the formatter reads it.
    pub fn erased(&self) -> std::borrow::Cow<'_, TypeAnnotation> {
        match self {
            TypeAnnotation::Generic(g) => {
                std::borrow::Cow::Owned(TypeAnnotation::Simple(g.name.clone(), g.span))
            }
            t => std::borrow::Cow::Borrowed(t),
        }
    }
}

/// A literal value used in type position (`"a"`, `42`, `true`).
#[derive(Debug, Clone, PartialEq)]
pub enum TypeLiteral {
    Str(Arc<str>),
    Num(f64),
    Bool(bool),
}

/// Function parameter with optional type annotation and default value.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedParam {
    pub name: Arc<str>,
    pub name_span: Span,
    pub type_ann: Option<TypeAnnotation>,
    pub default: Option<Expr>,
}

/// Single formal parameter: simple identifier or destructuring pattern.
#[derive(Debug, Clone, PartialEq)]
pub enum FunParam {
    Simple(TypedParam),
    Destructure {
        pattern: DestructPattern,
        type_ann: Option<TypeAnnotation>,
        default: Option<Expr>,
    },
}

impl FunParam {
    /// Variable names introduced by this formal parameter.
    pub fn bound_names(&self) -> Vec<Arc<str>> {
        let mut out = Vec::new();
        match self {
            FunParam::Simple(tp) => out.push(Arc::clone(&tp.name)),
            FunParam::Destructure { pattern, .. } => {
                Self::collect_pattern_binding_names(pattern, &mut out);
            }
        }
        out
    }

    pub fn collect_pattern_binding_names(pattern: &DestructPattern, out: &mut Vec<Arc<str>>) {
        match pattern {
            DestructPattern::Array(elements) => {
                for el in elements.iter().flatten() {
                    match el {
                        DestructElement::Ident(n, _) => out.push(Arc::clone(n)),
                        DestructElement::Pattern(p) => {
                            Self::collect_pattern_binding_names(p, out);
                        }
                        DestructElement::Rest(n, _) => out.push(Arc::clone(n)),
                    }
                }
            }
            DestructPattern::Object(props) => {
                for prop in props {
                    match &prop.value {
                        DestructElement::Ident(n, _) => out.push(Arc::clone(n)),
                        DestructElement::Pattern(p) => {
                            Self::collect_pattern_binding_names(p, out);
                        }
                        DestructElement::Rest(n, _) => out.push(Arc::clone(n)),
                    }
                }
            }
        }
    }
}

/// Destructuring pattern for array or object destructuring
#[derive(Debug, Clone, PartialEq)]
pub enum DestructPattern {
    /// Array destructuring: [a, b, c] or [a, , c]
    Array(Vec<Option<DestructElement>>),
    /// Object destructuring: { a, b: renamed, c }
    Object(Vec<DestructProp>),
}

/// Element in array destructuring pattern
#[derive(Debug, Clone, PartialEq)]
pub enum DestructElement {
    /// Simple binding: a
    Ident(Arc<str>, Span),
    /// Nested pattern: [a, b] or { x, y }
    Pattern(Box<DestructPattern>),
    /// Rest element: ...rest
    Rest(Arc<str>, Span),
}

/// Property in object destructuring pattern
#[derive(Debug, Clone, PartialEq)]
pub struct DestructProp {
    /// Original property name in source object
    pub key: Arc<str>,
    /// Binding name (may be same as key or renamed)
    pub value: DestructElement,
}

/// Import specifier: named (a, b: c), namespace (* as M), or default (X)
#[derive(Debug, Clone, PartialEq)]
pub enum ImportSpecifier {
    /// Named: { foo } or { foo as bar }
    Named {
        name: Arc<str>,
        name_span: Span,
        alias: Option<Arc<str>>,
        alias_span: Option<Span>,
    },
    /// Namespace: * as M
    Namespace { name: Arc<str>, name_span: Span },
    /// Default: import X from "..."
    Default { name: Arc<str>, name_span: Span },
}

/// Export declaration: named (const/let/fn) or default
#[derive(Debug, Clone, PartialEq)]
pub enum ExportDeclaration {
    /// export const x = 1 / export let x / export fn f() {}
    Named(Box<Statement>),
    /// export default expr
    Default(Expr),
    /// Re-export from another module (#305):
    ///   `export { foo, bar as inc } from "./m"`  -> specifiers, all=false, from=Some
    ///   `export * from "./m"`                    -> specifiers=[], all=true, from=Some
    ///   `export { a, b as c }`                   -> specifiers, all=false, from=None (#415 —
    ///                                               a LOCAL named export of already-declared bindings)
    /// Specifiers reuse `ImportSpecifier::Named` (`{ a as b }`).
    ReExport {
        specifiers: Vec<ImportSpecifier>,
        all: bool,
        from: Option<Arc<str>>,
        span: Span,
    },
}

#[derive(Debug, Clone)]
pub struct Program {
    pub statements: Vec<Statement>,
}

/// #469: adopt a Go/Rust/Swift-style `main` entry point.
///
/// tish runs top-level statements (JS module semantics), so `fn main() { … }` on its own defines a
/// function that is never called — a footgun for devs coming from compiled languages (the native
/// server case: `fn main() { serve(...) }` silently exits). This appends a synthetic `main()`
/// invocation to the ENTRY program's top-level statements so a defined `main` actually runs: top-level
/// statements still execute first (module init), then `main`.
///
/// Deliberately conservative to avoid a double-invocation: it fires ONLY when a top-level `main`
/// function is declared AND the program does not already invoke `main()` itself at top level (the
/// JS-habit `fn main(){…}; main()` shape). This must be applied to the entry module only (not imported
/// modules) and identically for every backend — call it from `merge_modules` so interp/vm/native/js
/// stay consistent by construction.
///
/// The synthetic call is a plain `main()` (never `await main()`), even for `async fn main`: a blocking
/// server main never returns anyway, and the interpreter cannot `await` a user async function's result
/// (a separate pre-existing gap), so an unwrapped call is the one form that behaves identically on
/// every backend.
///
/// Note: this is a tish-specific divergence from JS/node (node does not auto-call `main`); test it via
/// interp==vm==native cross-checks, and pair any `.tish` fixture with a `.js` that calls `main()`
/// explicitly so the node reference matches.
pub fn append_main_entry(statements: &mut Vec<Statement>) {
    // A top-level `fn main` / `async fn main` declaration.
    let has_main = statements.iter().any(|s| {
        matches!(s, Statement::FunDecl { name, .. } if &**name == "main")
    });
    if !has_main {
        return;
    }
    // Already invoked at top level? Then the user is driving it — don't double-call.
    fn is_main_call(expr: &Expr) -> bool {
        match expr {
            Expr::Call { callee, .. } => {
                matches!(callee.as_ref(), Expr::Ident { name, .. } if &**name == "main")
            }
            Expr::Await { operand, .. } => is_main_call(operand),
            _ => false,
        }
    }
    let already_called = statements
        .iter()
        .any(|s| matches!(s, Statement::ExprStmt { expr, .. } if is_main_call(expr)));
    if already_called {
        return;
    }
    let span = Span::default();
    let call = Expr::Call {
        callee: Box::new(Expr::Ident {
            name: Arc::from("main"),
            span,
        }),
        args: Vec::new(),
        span,
    };
    statements.push(Statement::ExprStmt { expr: call, span });
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Block {
        statements: Vec<Statement>,
        span: Span,
    },
    VarDecl {
        name: Arc<str>,
        name_span: Span,
        mutable: bool, // true for `let`, false for `const`
        type_ann: Option<TypeAnnotation>,
        init: Option<Expr>,
        span: Span,
    },
    /// Variable declaration with destructuring pattern
    VarDeclDestructure {
        pattern: DestructPattern,
        mutable: bool,
        init: Expr,
        span: Span,
    },
    /// A transparent group of statements that execute in the *current* scope
    /// (no new block scope). Produced for comma-separated declarators
    /// (`let a = 1, b = 2`) so each declarator lowers to its own VarDecl while
    /// still occupying a single statement slot (e.g. a `for` initializer).
    Multi {
        statements: Vec<Statement>,
        span: Span,
    },
    ExprStmt {
        expr: Expr,
        span: Span,
    },
    If {
        cond: Expr,
        then_branch: Box<Statement>,
        else_branch: Option<Box<Statement>>,
        span: Span,
    },
    While {
        cond: Expr,
        body: Box<Statement>,
        span: Span,
    },
    For {
        init: Option<Box<Statement>>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Box<Statement>,
        span: Span,
    },
    ForOf {
        name: Arc<str>,
        name_span: Span,
        iterable: Expr,
        body: Box<Statement>,
        span: Span,
    },
    /// `for (let k in object)` — iterates the object's own enumerable keys (JS `for-in` semantics).
    /// Distinct from `ForOf` (which iterates values). Kept as a first-class node so every backend
    /// enumerates keys consistently and `tish fmt` round-trips `for-in`.
    ForIn {
        name: Arc<str>,
        name_span: Span,
        object: Expr,
        body: Box<Statement>,
        span: Span,
    },
    Return {
        value: Option<Expr>,
        span: Span,
    },
    Break {
        span: Span,
    },
    Continue {
        span: Span,
    },
    FunDecl {
        async_: bool,
        name: Arc<str>,
        name_span: Span,
        params: Vec<FunParam>,
        rest_param: Option<TypedParam>,
        return_type: Option<TypeAnnotation>,
        body: Box<Statement>,
        span: Span,
    },
    Switch {
        expr: Expr,
        cases: Vec<(Option<Expr>, Vec<Statement>)>,
        default_body: Option<Vec<Statement>>,
        span: Span,
    },
    DoWhile {
        body: Box<Statement>,
        cond: Expr,
        span: Span,
    },
    Throw {
        value: Expr,
        span: Span,
    },
    Try {
        body: Box<Statement>,
        catch_param: Option<Arc<str>>,
        catch_param_span: Option<Span>,
        catch_body: Option<Box<Statement>>,
        finally_body: Option<Box<Statement>>,
        span: Span,
    },
    Import {
        specifiers: Vec<ImportSpecifier>,
        from: Arc<str>,
        span: Span,
    },
    Export {
        declaration: Box<ExportDeclaration>,
        span: Span,
    },
    /// `type Name = Type` (erased at runtime; for checker / declaration files).
    TypeAlias {
        name: Arc<str>,
        name_span: Span,
        ty: TypeAnnotation,
        span: Span,
    },
    /// `declare let name: T` or `declare const name: T`
    DeclareVar {
        name: Arc<str>,
        name_span: Span,
        type_ann: Option<TypeAnnotation>,
        const_: bool,
        span: Span,
    },
    /// `declare [async] function name(...): R` (no body).
    DeclareFun {
        async_: bool,
        name: Arc<str>,
        name_span: Span,
        params: Vec<FunParam>,
        rest_param: Option<TypedParam>,
        return_type: Option<TypeAnnotation>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal {
        value: Literal,
        span: Span,
    },
    Ident {
        name: Arc<str>,
        span: Span,
    },
    Binary {
        left: Box<Expr>,
        op: BinOp,
        right: Box<Expr>,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
        span: Span,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
        span: Span,
    },
    /// `new` expression (JavaScript target). `callee` is the constructor reference; `args` may be empty.
    New {
        callee: Box<Expr>,
        args: Vec<CallArg>,
        span: Span,
    },
    Member {
        object: Box<Expr>,
        prop: MemberProp,
        optional: bool,
        span: Span,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
        optional: bool,
        span: Span,
    },
    Conditional {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Box<Expr>,
        span: Span,
    },
    NullishCoalesce {
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    Array {
        elements: Vec<ArrayElement>,
        span: Span,
    },
    Object {
        props: Vec<ObjectProp>,
        span: Span,
    },
    Assign {
        name: Arc<str>,
        value: Box<Expr>,
        span: Span,
    },
    TypeOf {
        operand: Box<Expr>,
        span: Span,
    },
    /// `delete obj.prop` / `delete obj[key]` — removes a property, evaluates to a boolean.
    Delete {
        target: Box<Expr>,
        span: Span,
    },
    PostfixInc {
        name: Arc<str>,
        span: Span,
    },
    PostfixDec {
        name: Arc<str>,
        span: Span,
    },
    PrefixInc {
        name: Arc<str>,
        span: Span,
    },
    PrefixDec {
        name: Arc<str>,
        span: Span,
    },
    CompoundAssign {
        name: Arc<str>,
        op: CompoundOp,
        value: Box<Expr>,
        span: Span,
    },
    LogicalAssign {
        name: Arc<str>,
        op: LogicalAssignOp,
        value: Box<Expr>,
        span: Span,
    },
    /// Property assignment: obj.prop = value
    MemberAssign {
        object: Box<Expr>,
        prop: Arc<str>,
        value: Box<Expr>,
        span: Span,
    },
    /// Index assignment: arr[index] = value
    IndexAssign {
        object: Box<Expr>,
        index: Box<Expr>,
        value: Box<Expr>,
        span: Span,
    },
    /// Arrow function: (params) => body
    ArrowFunction {
        /// `true` for `async () => …` (#428) — the body runs in async context (`await` allowed) and
        /// the JS target emits an `async` prefix. Non-async arrows have `async_: false`.
        async_: bool,
        params: Vec<FunParam>,
        body: ArrowBody,
        span: Span,
    },
    /// Template literal: `text ${expr} text`
    TemplateLiteral {
        quasis: Vec<Arc<str>>, // Static string parts (n+1 for n expressions)
        exprs: Vec<Expr>,      // Interpolated expressions (n)
        span: Span,
    },
    /// Await expression: await operand
    Await {
        operand: Box<Expr>,
        span: Span,
    },
    /// JSX element: <Tag props>children</Tag>
    JsxElement {
        tag: Arc<str>,
        /// Span of the tag name in the opening tag (`<`**`Foo`**`>`), for go-to-def / rename.
        tag_span: Span,
        /// Span of the tag name in the closing tag (`</`**`Foo`**`>`); `None` for self-closing
        /// (`<Foo/>`). Renaming a component must update both, or `<Bar></Foo>` would be invalid.
        close_tag_span: Option<Span>,
        props: Vec<JsxProp>,
        children: Vec<JsxChild>,
        span: Span,
    },
    /// JSX fragment: <>children</>
    JsxFragment {
        children: Vec<JsxChild>,
        span: Span,
    },
    /// Native module load: import { x } from 'tish:egui' → loads from tishlang_runtime
    NativeModuleLoad {
        spec: Arc<str>,
        export_name: Arc<str>,
        span: Span,
    },
}

/// JSX attribute/prop
#[derive(Debug, Clone, PartialEq)]
pub enum JsxProp {
    /// name="value" or name={expr} or name (boolean shorthand)
    Attr { name: Arc<str>, value: JsxAttrValue },
    /// {...expr}
    Spread(Expr),
}

/// JSX attribute value
#[derive(Debug, Clone, PartialEq)]
pub enum JsxAttrValue {
    /// "literal string"
    String(Arc<str>),
    /// {expr}
    Expr(Expr),
    /// name without value (e.g. disabled) = true
    ImplicitTrue,
}

/// JSX child node
#[derive(Debug, Clone, PartialEq)]
pub enum JsxChild {
    /// Text content
    Text(Arc<str>),
    /// {expr} or nested element
    Expr(Expr),
}

impl Expr {
    /// Return the source span for this expression.
    pub fn span(&self) -> Span {
        match self {
            Expr::Literal { span, .. } => *span,
            Expr::Ident { span, .. } => *span,
            Expr::Binary { span, .. } => *span,
            Expr::Unary { span, .. } => *span,
            Expr::Call { span, .. } => *span,
            Expr::New { span, .. } => *span,
            Expr::Member { span, .. } => *span,
            Expr::Index { span, .. } => *span,
            Expr::Conditional { span, .. } => *span,
            Expr::NullishCoalesce { span, .. } => *span,
            Expr::Array { span, .. } => *span,
            Expr::Object { span, .. } => *span,
            Expr::Assign { span, .. } => *span,
            Expr::TypeOf { span, .. } => *span,
            Expr::Delete { span, .. } => *span,
            Expr::PostfixInc { span, .. } => *span,
            Expr::PostfixDec { span, .. } => *span,
            Expr::PrefixInc { span, .. } => *span,
            Expr::PrefixDec { span, .. } => *span,
            Expr::CompoundAssign { span, .. } => *span,
            Expr::LogicalAssign { span, .. } => *span,
            Expr::MemberAssign { span, .. } => *span,
            Expr::IndexAssign { span, .. } => *span,
            Expr::ArrowFunction { span, .. } => *span,
            Expr::TemplateLiteral { span, .. } => *span,
            Expr::Await { span, .. } => *span,
            Expr::JsxElement { span, .. } => *span,
            Expr::JsxFragment { span, .. } => *span,
            Expr::NativeModuleLoad { span, .. } => *span,
        }
    }
}

/// Body of an arrow function: either an expression or a block
#[derive(Debug, Clone, PartialEq)]
pub enum ArrowBody {
    Expr(Box<Expr>),
    Block(Box<Statement>),
}

/// Array element: either a regular expression or spread element
#[derive(Debug, Clone, PartialEq)]
pub enum ArrayElement {
    Expr(Expr),
    Spread(Expr),
}

/// Object property: either a regular key-value pair or spread.
///
/// The `Span` on `KeyValue` is the key token's source span, so diagnostics (e.g. duplicate-key)
/// can point at the key rather than the enclosing `{` (#143). Synthesized object literals use a
/// zero span. Per AST convention the span participates in PartialEq.
#[derive(Debug, Clone, PartialEq)]
pub enum ObjectProp {
    KeyValue(Arc<str>, Expr, Span),
    Spread(Expr),
}

/// Function call argument: either a regular argument or spread
#[derive(Debug, Clone, PartialEq)]
pub enum CallArg {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    Add, // +=
    Sub, // -=
    Mul, // *=
    Div, // /=
    Mod, // %=
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalAssignOp {
    AndAnd,  // &&=
    OrOr,    // ||=
    Nullish, // ??=
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Number(f64),
    String(Arc<str>),
    Bool(bool),
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// `>>>` — unsigned (logical) right shift; JS ToUint32 semantics.
    UShr,
    In,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
    BitNot,
    Void,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MemberProp {
    /// Property name in `obj.prop` / `obj?.prop` (span covers **prop** only).
    Name {
        name: Arc<str>,
        span: Span,
    },
    Expr(Box<Expr>), // for computed property
}

impl Statement {
    /// Source span covering this statement (including nested bodies where applicable).
    pub fn span(&self) -> Span {
        match self {
            Statement::Block { span, .. }
            | Statement::VarDecl { span, .. }
            | Statement::VarDeclDestructure { span, .. }
            | Statement::Multi { span, .. }
            | Statement::ExprStmt { span, .. }
            | Statement::If { span, .. }
            | Statement::While { span, .. }
            | Statement::For { span, .. }
            | Statement::ForOf { span, .. }
            | Statement::ForIn { span, .. }
            | Statement::Return { span, .. }
            | Statement::Break { span, .. }
            | Statement::Continue { span, .. }
            | Statement::FunDecl { span, .. }
            | Statement::Switch { span, .. }
            | Statement::DoWhile { span, .. }
            | Statement::Throw { span, .. }
            | Statement::Try { span, .. }
            | Statement::Import { span, .. }
            | Statement::Export { span, .. }
            | Statement::TypeAlias { span, .. }
            | Statement::DeclareVar { span, .. }
            | Statement::DeclareFun { span, .. } => *span,
        }
    }
}
