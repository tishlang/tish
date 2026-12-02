//! #780: writing to a `const` throws `TypeError: Assignment to constant variable.` at run time, as
//! in JS.
//!
//! The VM and the interpreter check this themselves. The native backends bind a `const` as an
//! immutable Rust `let`, so a write to one failed in rustc (`E0594`) instead of throwing. This pass
//! rewrites each write to a `const` binding into a call that evaluates the right-hand side (its
//! effects happen, as in JS) and then throws:
//!
//! ```text
//! c = v      →  ((__tish_const_rhs) => { throw new TypeError("Assignment to constant variable.") })(v)
//! c++ / ++c  →  (() => { throw new TypeError("Assignment to constant variable.") })()
//! ```
//!
//! Bindings are resolved lexically: a `let`, parameter, function or catch binding of the same name
//! in an inner scope shadows the `const`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::*;

const MESSAGE: &str = "Assignment to constant variable.";
const RHS: &str = "__tish_const_rhs";

/// Rewrite every write to a `const` binding in `stmts` (see the module docs).
pub fn lower_const_assignments(stmts: &mut [Statement]) {
    let mut scopes = Scopes(vec![HashMap::new()]);
    for s in stmts.iter_mut() {
        scopes.stmt(s);
    }
}

/// A copy of `stmts` with [`lower_const_assignments`] applied, or `None` when nothing writes to a
/// `const` (so callers can skip the clone).
pub fn lowered_const_copy(stmts: &[Statement]) -> Option<Vec<Statement>> {
    let mut out = stmts.to_vec();
    lower_const_assignments(&mut out);
    if out == stmts {
        None
    } else {
        Some(out)
    }
}

/// Innermost scope last; each maps a name to whether it is a `const`.
struct Scopes(Vec<HashMap<Arc<str>, bool>>);

impl Scopes {
    fn declare(&mut self, name: &Arc<str>, is_const: bool) {
        if let Some(top) = self.0.last_mut() {
            top.insert(Arc::clone(name), is_const);
        }
    }

    fn is_const(&self, name: &str) -> bool {
        self.0
            .iter()
            .rev()
            .find_map(|frame| frame.get(name).copied())
            .unwrap_or(false)
    }

    fn scoped(&mut self, f: impl FnOnce(&mut Self)) {
        self.0.push(HashMap::new());
        f(self);
        self.0.pop();
    }

    fn declare_params(&mut self, params: &[FunParam]) {
        for p in params {
            for n in p.bound_names() {
                self.declare(&n, false);
            }
        }
    }

    fn params(&mut self, params: &mut [FunParam]) {
        for p in params {
            match p {
                FunParam::Simple(tp) => {
                    if let Some(e) = &mut tp.default {
                        self.expr(e);
                    }
                }
                FunParam::Destructure { default: Some(e), .. } => self.expr(e),
                FunParam::Destructure { .. } => {}
            }
        }
    }

    fn stmts(&mut self, stmts: &mut [Statement]) {
        for s in stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &mut Statement) {
        match s {
            Statement::Block { statements, .. } => self.scoped(|sc| sc.stmts(statements)),
            // `let a = 1, b = 2` declares into the enclosing scope.
            Statement::Multi { statements, .. } => self.stmts(statements),
            Statement::VarDecl { name, mutable, init, .. } => {
                if let Some(e) = init {
                    self.expr(e);
                }
                self.declare(name, !*mutable);
            }
            Statement::VarDeclDestructure { pattern, mutable, init, .. } => {
                self.expr(init);
                let mut names = Vec::new();
                FunParam::collect_pattern_binding_names(pattern, &mut names);
                for n in &names {
                    self.declare(n, !*mutable);
                }
            }
            Statement::ExprStmt { expr, .. } | Statement::Throw { value: expr, .. } => self.expr(expr),
            Statement::If { cond, then_branch, else_branch, .. } => {
                self.expr(cond);
                self.scoped(|sc| sc.stmt(then_branch));
                if let Some(e) = else_branch {
                    self.scoped(|sc| sc.stmt(e));
                }
            }
            Statement::While { cond, body, .. } | Statement::DoWhile { body, cond, .. } => {
                self.expr(cond);
                self.scoped(|sc| sc.stmt(body));
            }
            Statement::For { init, cond, update, body, .. } => self.scoped(|sc| {
                if let Some(i) = init {
                    sc.stmt(i);
                }
                if let Some(c) = cond {
                    sc.expr(c);
                }
                if let Some(u) = update {
                    sc.expr(u);
                }
                sc.scoped(|sc| sc.stmt(body));
            }),
            Statement::ForOf { name, iterable: e, body, .. }
            | Statement::ForIn { name, object: e, body, .. } => {
                self.expr(e);
                self.scoped(|sc| {
                    sc.declare(name, false);
                    sc.stmt(body);
                });
            }
            Statement::Return { value, .. } => {
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            Statement::FunDecl { name, params, rest_param, body, .. } => {
                self.declare(name, false);
                self.scoped(|sc| {
                    sc.declare_params(params);
                    if let Some(r) = rest_param {
                        sc.declare(&r.name, false);
                    }
                    sc.params(params);
                    sc.stmt(body);
                });
            }
            Statement::Switch { expr, cases, default_body, .. } => {
                self.expr(expr);
                self.scoped(|sc| {
                    for (c, b) in cases.iter_mut() {
                        if let Some(c) = c {
                            sc.expr(c);
                        }
                        sc.stmts(b);
                    }
                    if let Some(b) = default_body {
                        sc.stmts(b);
                    }
                });
            }
            Statement::Try { body, catch_param, catch_body, finally_body, .. } => {
                self.scoped(|sc| sc.stmt(body));
                if let Some(c) = catch_body {
                    self.scoped(|sc| {
                        if let Some(p) = catch_param {
                            sc.declare(p, false);
                        }
                        sc.stmt(c);
                    });
                }
                if let Some(f) = finally_body {
                    self.scoped(|sc| sc.stmt(f));
                }
            }
            Statement::Export { declaration, .. } => match declaration.as_mut() {
                ExportDeclaration::Named(s) => self.stmt(s),
                ExportDeclaration::Default(e) => self.expr(e),
                _ => {}
            },
            Statement::Break { .. }
            | Statement::Continue { .. }
            | Statement::Import { .. }
            | Statement::TypeAlias { .. }
            | Statement::DeclareVar { .. }
            | Statement::DeclareFun { .. } => {}
        }
    }

    fn args(&mut self, args: &mut [CallArg]) {
        for a in args {
            match a {
                CallArg::Expr(e) | CallArg::Spread(e) => self.expr(e),
            }
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        match e {
            Expr::Assign { name, value, span }
            | Expr::CompoundAssign { name, value, span, .. }
            | Expr::LogicalAssign { name, value, span, .. } => {
                self.expr(value);
                if self.is_const(name) {
                    let span = *span;
                    let rhs = std::mem::replace(value.as_mut(), Expr::Literal { value: Literal::Null, span });
                    *e = throwing_call(Some(rhs), span);
                }
            }
            Expr::PostfixInc { name, span }
            | Expr::PostfixDec { name, span }
            | Expr::PrefixInc { name, span }
            | Expr::PrefixDec { name, span } => {
                if self.is_const(name) {
                    let span = *span;
                    *e = throwing_call(None, span);
                }
            }
            Expr::Binary { left, right, .. } | Expr::NullishCoalesce { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { operand, .. }
            | Expr::TypeOf { operand, .. }
            | Expr::Await { operand, .. }
            | Expr::Delete { target: operand, .. } => self.expr(operand),
            Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
                self.expr(callee);
                self.args(args);
            }
            Expr::Member { object, prop, .. } => {
                self.expr(object);
                if let MemberProp::Expr(k) = prop {
                    self.expr(k);
                }
            }
            Expr::Index { object, index, .. } => {
                self.expr(object);
                self.expr(index);
            }
            Expr::Conditional { cond, then_branch, else_branch, .. } => {
                self.expr(cond);
                self.expr(then_branch);
                self.expr(else_branch);
            }
            Expr::Array { elements, .. } => {
                for el in elements {
                    match el {
                        ArrayElement::Expr(x) | ArrayElement::Spread(x) => self.expr(x),
                    }
                }
            }
            Expr::Object { props, .. } => {
                for p in props {
                    match p {
                        ObjectProp::KeyValue(_, v, _) | ObjectProp::Spread(v) => self.expr(v),
                    }
                }
            }
            Expr::MemberAssign { object, value, .. } => {
                self.expr(object);
                self.expr(value);
            }
            Expr::IndexAssign { object, index, value, .. } => {
                self.expr(object);
                self.expr(index);
                self.expr(value);
            }
            Expr::ArrowFunction { params, body, .. } => self.scoped(|sc| {
                sc.declare_params(params);
                sc.params(params);
                match body {
                    ArrowBody::Expr(x) => sc.expr(x),
                    ArrowBody::Block(b) => sc.stmt(b),
                }
            }),
            Expr::TemplateLiteral { exprs, .. } => {
                for x in exprs {
                    self.expr(x);
                }
            }
            Expr::JsxElement { props, children, .. } => {
                for p in props {
                    match p {
                        JsxProp::Spread(x) => self.expr(x),
                        JsxProp::Attr { value, .. } => {
                            if let JsxAttrValue::Expr(x) = value {
                                self.expr(x);
                            }
                        }
                    }
                }
                self.jsx_children(children);
            }
            Expr::JsxFragment { children, .. } => self.jsx_children(children),
            Expr::Literal { .. } | Expr::Ident { .. } | Expr::NativeModuleLoad { .. } => {}
        }
    }

    fn jsx_children(&mut self, children: &mut [JsxChild]) {
        for c in children {
            if let JsxChild::Expr(x) = c {
                self.expr(x);
            }
        }
    }
}

/// `((__tish_const_rhs) => { throw new TypeError(MESSAGE) })(rhs)`, or the no-argument form.
fn throwing_call(rhs: Option<Expr>, span: Span) -> Expr {
    let throw = Statement::Throw {
        value: Expr::New {
            callee: Box::new(Expr::Ident { name: Arc::from("TypeError"), span }),
            args: vec![CallArg::Expr(Expr::Literal {
                value: Literal::String(Arc::from(MESSAGE)),
                span,
            })],
            span,
        },
        span,
    };
    let (params, args) = match rhs {
        Some(v) => (
            vec![FunParam::Simple(TypedParam {
                name: Arc::from(RHS),
                name_span: span,
                type_ann: None,
                default: None,
            })],
            vec![CallArg::Expr(v)],
        ),
        None => (Vec::new(), Vec::new()),
    };
    Expr::Call {
        callee: Box::new(Expr::ArrowFunction {
            async_: false,
            params,
            body: ArrowBody::Block(Box::new(Statement::Block { statements: vec![throw], span })),
            span,
        }),
        args,
        span,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(n: &str) -> Expr {
        Expr::Ident { name: Arc::from(n), span: Span::default() }
    }

    fn decl(n: &str, mutable: bool) -> Statement {
        Statement::VarDecl {
            name: Arc::from(n),
            name_span: Span::default(),
            mutable,
            type_ann: None,
            init: Some(Expr::Literal { value: Literal::Number(1.0), span: Span::default() }),
            span: Span::default(),
        }
    }

    fn assign(n: &str) -> Statement {
        Statement::ExprStmt {
            expr: Expr::Assign { name: Arc::from(n), value: Box::new(ident("v")), span: Span::default() },
            span: Span::default(),
        }
    }

    #[test]
    fn rewrites_const_writes_and_respects_shadowing() {
        let mut prog = vec![
            decl("c", false),
            decl("l", true),
            assign("c"),
            assign("l"),
            Statement::Block { statements: vec![decl("c", true), assign("c")], span: Span::default() },
        ];
        lower_const_assignments(&mut prog);
        let is_throwing = |s: &Statement| {
            matches!(s, Statement::ExprStmt { expr: Expr::Call { callee, .. }, .. }
                if matches!(callee.as_ref(), Expr::ArrowFunction { .. }))
        };
        assert!(is_throwing(&prog[2]), "write to const not rewritten");
        assert!(!is_throwing(&prog[3]), "write to let rewritten");
        let Statement::Block { statements, .. } = &prog[4] else { panic!() };
        assert!(!is_throwing(&statements[1]), "shadowing let ignored");
    }
}
