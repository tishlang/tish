//! #780: a write to a `const` binding is a compile error.
//!
//! The interpreter reports it when the write runs. The bytecode compiler and the native backends
//! check the whole program up front instead: the VM used to let the write through, and native output
//! binds a `const` as an immutable Rust `let`, so it failed inside rustc (`E0594`) rather than with a
//! Tish error.
//!
//! Bindings are resolved lexically: a `let`, parameter, function or catch binding of the same name in
//! an inner scope shadows the `const`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::*;

/// The first write to a `const` binding in a program.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstAssignment {
    pub name: Arc<str>,
    pub span: Span,
}

impl std::fmt::Display for ConstAssignment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Cannot assign to const variable: {} (line {}, column {})",
            self.name, self.span.start.0, self.span.start.1
        )
    }
}

/// Find the first write to a `const` binding in `stmts`, if any (see the module docs).
pub fn find_const_assignment(stmts: &[Statement]) -> Option<ConstAssignment> {
    let mut scopes = Scopes { frames: vec![HashMap::new()], found: None };
    for s in stmts {
        scopes.stmt(s);
        if scopes.found.is_some() {
            break;
        }
    }
    scopes.found
}

/// Innermost scope last; each maps a name to whether it is a `const`.
struct Scopes {
    frames: Vec<HashMap<Arc<str>, bool>>,
    found: Option<ConstAssignment>,
}

impl Scopes {
    fn declare(&mut self, name: &Arc<str>, is_const: bool) {
        if let Some(top) = self.frames.last_mut() {
            top.insert(Arc::clone(name), is_const);
        }
    }

    fn is_const(&self, name: &str) -> bool {
        self.frames
            .iter()
            .rev()
            .find_map(|frame| frame.get(name).copied())
            .unwrap_or(false)
    }

    fn write(&mut self, name: &Arc<str>, span: Span) {
        if self.found.is_none() && self.is_const(name) {
            self.found = Some(ConstAssignment { name: Arc::clone(name), span });
        }
    }

    fn scoped(&mut self, f: impl FnOnce(&mut Self)) {
        self.frames.push(HashMap::new());
        f(self);
        self.frames.pop();
    }

    fn declare_params(&mut self, params: &[FunParam]) {
        for p in params {
            for n in p.bound_names() {
                self.declare(&n, false);
            }
        }
    }

    fn params(&mut self, params: &[FunParam]) {
        for p in params {
            match p {
                FunParam::Simple(tp) => {
                    if let Some(e) = &tp.default {
                        self.expr(e);
                    }
                }
                FunParam::Destructure { default: Some(e), .. } => self.expr(e),
                FunParam::Destructure { .. } => {}
            }
        }
    }

    fn stmts(&mut self, stmts: &[Statement]) {
        for s in stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &Statement) {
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
                    for (c, b) in cases.iter() {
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
            Statement::Export { declaration, .. } => match declaration.as_ref() {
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

    fn args(&mut self, args: &[CallArg]) {
        for a in args {
            match a {
                CallArg::Expr(e) | CallArg::Spread(e) => self.expr(e),
            }
        }
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Assign { name, value, span }
            | Expr::CompoundAssign { name, value, span, .. }
            | Expr::LogicalAssign { name, value, span, .. } => {
                self.expr(value);
                self.write(name, *span);
            }
            Expr::PostfixInc { name, span }
            | Expr::PostfixDec { name, span }
            | Expr::PrefixInc { name, span }
            | Expr::PrefixDec { name, span } => self.write(name, *span),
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

    fn jsx_children(&mut self, children: &[JsxChild]) {
        for c in children {
            if let JsxChild::Expr(x) = c {
                self.expr(x);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(stmts: Vec<Statement>) -> Option<Arc<str>> {
        find_const_assignment(&stmts).map(|c| c.name)
    }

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
    fn finds_const_writes_and_respects_shadowing() {
        assert_eq!(check(vec![decl("c", false), assign("c")]).as_deref(), Some("c"));
        assert_eq!(check(vec![decl("l", true), assign("l")]), None);
        let shadowed =
            Statement::Block { statements: vec![decl("c", true), assign("c")], span: Span::default() };
        assert_eq!(check(vec![decl("c", false), shadowed]), None);
    }
}
