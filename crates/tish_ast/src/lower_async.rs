//! #791: calling an `async fn` returns a Promise, as in JS.
//!
//! The non-JS backends run an async function's body synchronously (`await` blocks), so its call used
//! to evaluate to the bare return value: `asyncFn().then(…)` failed and a throw escaped the call. This
//! pass rewrites every async function body so the call settles a Promise instead:
//!
//! ```text
//! async fn f(a) { BODY }
//!   →
//! async fn f(a) {
//!   try { BODY' ; return Promise.resolve(null) }
//!   catch (__tish_async_err) { return Promise.reject(__tish_async_err) }
//! }
//! ```
//!
//! where `BODY'` has each of its own `return x` (not those of nested functions) turned into
//! `return Promise.resolve(x)`. `Promise.resolve` adopts a returned promise, so `return otherAsync()`
//! still settles with that promise's result. The body still runs synchronously up to the call's
//! return, so `await asyncFn()` behaves as before.
//!
//! The JS backend does not run this pass: JS engines implement `async` natively.

use std::sync::Arc;

use crate::*;

const ERR: &str = "__tish_async_err";

/// Lower every `async` function in `stmts` (see the module docs). When the program ends with the
/// synthetic `main()` call of an `async fn main` (#469), it becomes `await main()`, so a rejected main
/// still fails the program instead of being dropped with its promise.
pub fn lower_async_functions(stmts: &mut [Statement]) {
    for s in stmts.iter_mut() {
        stmt(s);
    }
    let async_main = stmts
        .iter()
        .any(|s| matches!(s, Statement::FunDecl { async_: true, name, .. } if &**name == "main"));
    if async_main {
        if let Some(Statement::ExprStmt { expr, .. }) = stmts.last_mut() {
            if matches!(expr, Expr::Call { callee, args, .. }
                if args.is_empty() && matches!(callee.as_ref(), Expr::Ident { name, .. } if &**name == "main"))
            {
                let span = expr.span();
                let call = std::mem::replace(expr, Expr::Literal { value: Literal::Null, span });
                *expr = Expr::Await { operand: Box::new(call), span };
            }
        }
    }
}

/// A lowered copy of `stmts`, or `None` when the program has no async function (nothing to do, so
/// callers keep using the original without paying for the copy's mutation).
pub fn lowered_async_copy(stmts: &[Statement]) -> Option<Vec<Statement>> {
    let mut copy = stmts.to_vec();
    let mut found = false;
    for s in copy.iter_mut() {
        walk_stmt(s, &mut |func| {
            found |= func.is_async();
            true
        });
    }
    if !found {
        return None;
    }
    lower_async_functions(&mut copy);
    Some(copy)
}

/// A function node found by the walker.
enum Func<'a> {
    Decl(&'a mut bool, &'a mut Box<Statement>),
    Arrow(&'a mut bool, &'a mut ArrowBody),
}

impl Func<'_> {
    fn is_async(&self) -> bool {
        match self {
            Func::Decl(a, _) | Func::Arrow(a, _) => **a,
        }
    }
}

fn stmt(s: &mut Statement) {
    walk_stmt(s, &mut |func| {
        if func.is_async() {
            match func {
                Func::Decl(_, body) => lower_body(body),
                Func::Arrow(_, body) => {
                    let block = match std::mem::replace(
                        body,
                        ArrowBody::Expr(Box::new(Expr::Literal {
                            value: Literal::Null,
                            span: Span::default(),
                        })),
                    ) {
                        ArrowBody::Block(b) => b,
                        ArrowBody::Expr(e) => {
                            let span = e.span();
                            Box::new(Statement::Block {
                                statements: vec![Statement::Return {
                                    value: Some(*e),
                                    span,
                                }],
                                span,
                            })
                        }
                    };
                    let mut block = block;
                    lower_body(&mut block);
                    *body = ArrowBody::Block(block);
                }
            }
        }
        true
    });
}

/// Rewrite one async function body in place. Nested functions were already handled by the walker
/// (it lowers inner functions before calling back for the outer one).
fn lower_body(body: &mut Box<Statement>) {
    let span = stmt_span(body);
    wrap_returns(body);
    let mut inner = vec![std::mem::replace(
        body.as_mut(),
        Statement::Block { statements: vec![], span },
    )];
    inner.push(Statement::Return {
        value: Some(promise_call("resolve", Expr::Literal { value: Literal::Null, span }, span)),
        span,
    });
    let reject = Statement::Return {
        value: Some(promise_call("reject", Expr::Ident { name: Arc::from(ERR), span }, span)),
        span,
    };
    **body = Statement::Block {
        statements: vec![Statement::Try {
            body: Box::new(Statement::Block { statements: inner, span }),
            catch_param: Some(Arc::from(ERR)),
            catch_param_span: Some(span),
            catch_body: Some(Box::new(Statement::Block { statements: vec![reject], span })),
            finally_body: None,
            span,
        }],
        span,
    };
}

fn promise_call(method: &str, arg: Expr, span: Span) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Member {
            object: Box::new(Expr::Ident { name: Arc::from("Promise"), span }),
            prop: MemberProp::Name { name: Arc::from(method), span },
            optional: false,
            span,
        }),
        args: vec![CallArg::Expr(arg)],
        span,
    }
}

/// `return x` → `return Promise.resolve(x)` for the returns of THIS function (not nested ones).
fn wrap_returns(s: &mut Statement) {
    match s {
        Statement::Return { value, span } => {
            let span = *span;
            let v = value.take().unwrap_or(Expr::Literal { value: Literal::Null, span });
            *value = Some(promise_call("resolve", v, span));
        }
        Statement::Block { statements, .. } | Statement::Multi { statements, .. } => {
            statements.iter_mut().for_each(wrap_returns)
        }
        Statement::If { then_branch, else_branch, .. } => {
            wrap_returns(then_branch);
            if let Some(e) = else_branch {
                wrap_returns(e);
            }
        }
        Statement::While { body, .. }
        | Statement::DoWhile { body, .. }
        | Statement::ForOf { body, .. }
        | Statement::ForIn { body, .. } => wrap_returns(body),
        Statement::For { init, body, .. } => {
            if let Some(i) = init {
                wrap_returns(i);
            }
            wrap_returns(body);
        }
        Statement::Switch { cases, default_body, .. } => {
            for (_, b) in cases.iter_mut() {
                b.iter_mut().for_each(wrap_returns);
            }
            if let Some(b) = default_body {
                b.iter_mut().for_each(wrap_returns);
            }
        }
        Statement::Try { body, catch_body, finally_body, .. } => {
            wrap_returns(body);
            if let Some(c) = catch_body {
                wrap_returns(c);
            }
            if let Some(f) = finally_body {
                wrap_returns(f);
            }
        }
        // Function declarations, expressions and everything else: their returns are not ours.
        _ => {}
    }
}

fn stmt_span(s: &Statement) -> Span {
    match s {
        Statement::Block { span, .. } => *span,
        _ => Span::default(),
    }
}

/// Post-order walk over every function in `s`: `on_func` sees inner functions before the function
/// that contains them, and returns whether to keep walking (always `true` here).
fn walk_stmt(s: &mut Statement, on_func: &mut dyn FnMut(Func) -> bool) {
    match s {
        Statement::Block { statements, .. } | Statement::Multi { statements, .. } => {
            for x in statements {
                walk_stmt(x, on_func);
            }
        }
        Statement::VarDecl { init, .. } => {
            if let Some(e) = init {
                walk_expr(e, on_func);
            }
        }
        Statement::VarDeclDestructure { pattern: _, init, .. } => walk_expr(init, on_func),
        Statement::ExprStmt { expr, .. } | Statement::Throw { value: expr, .. } => {
            walk_expr(expr, on_func)
        }
        Statement::If { cond, then_branch, else_branch, .. } => {
            walk_expr(cond, on_func);
            walk_stmt(then_branch, on_func);
            if let Some(e) = else_branch {
                walk_stmt(e, on_func);
            }
        }
        Statement::While { cond, body, .. } | Statement::DoWhile { body, cond, .. } => {
            walk_expr(cond, on_func);
            walk_stmt(body, on_func);
        }
        Statement::For { init, cond, update, body, .. } => {
            if let Some(i) = init {
                walk_stmt(i, on_func);
            }
            if let Some(c) = cond {
                walk_expr(c, on_func);
            }
            if let Some(u) = update {
                walk_expr(u, on_func);
            }
            walk_stmt(body, on_func);
        }
        Statement::ForOf { iterable: e, body, .. } | Statement::ForIn { object: e, body, .. } => {
            walk_expr(e, on_func);
            walk_stmt(body, on_func);
        }
        Statement::Return { value, .. } => {
            if let Some(e) = value {
                walk_expr(e, on_func);
            }
        }
        Statement::FunDecl { async_, params, body, .. } => {
            walk_params(params, on_func);
            walk_stmt(body, on_func);
            on_func(Func::Decl(async_, body));
        }
        Statement::Switch { expr, cases, default_body, .. } => {
            walk_expr(expr, on_func);
            for (c, b) in cases.iter_mut() {
                if let Some(c) = c {
                    walk_expr(c, on_func);
                }
                for x in b {
                    walk_stmt(x, on_func);
                }
            }
            if let Some(b) = default_body {
                for x in b {
                    walk_stmt(x, on_func);
                }
            }
        }
        Statement::Try { body, catch_body, finally_body, .. } => {
            walk_stmt(body, on_func);
            if let Some(c) = catch_body {
                walk_stmt(c, on_func);
            }
            if let Some(f) = finally_body {
                walk_stmt(f, on_func);
            }
        }
        Statement::Export { declaration, .. } => match declaration.as_mut() {
            ExportDeclaration::Named(s) => walk_stmt(s, on_func),
            ExportDeclaration::Default(e) => walk_expr(e, on_func),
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

fn walk_params(params: &mut [FunParam], on_func: &mut dyn FnMut(Func) -> bool) {
    for p in params {
        if let FunParam::Destructure { default: Some(e), .. } = p {
            walk_expr(e, on_func);
        }
    }
}

fn walk_args(args: &mut [CallArg], on_func: &mut dyn FnMut(Func) -> bool) {
    for a in args {
        match a {
            CallArg::Expr(e) | CallArg::Spread(e) => walk_expr(e, on_func),
        }
    }
}

fn walk_expr(e: &mut Expr, on_func: &mut dyn FnMut(Func) -> bool) {
    match e {
        Expr::Binary { left, right, .. } | Expr::NullishCoalesce { left, right, .. } => {
            walk_expr(left, on_func);
            walk_expr(right, on_func);
        }
        Expr::Unary { operand, .. }
        | Expr::TypeOf { operand, .. }
        | Expr::Await { operand, .. }
        | Expr::Delete { target: operand, .. } => walk_expr(operand, on_func),
        Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
            walk_expr(callee, on_func);
            walk_args(args, on_func);
        }
        Expr::Member { object, prop, .. } => {
            walk_expr(object, on_func);
            if let MemberProp::Expr(k) = prop {
                walk_expr(k, on_func);
            }
        }
        Expr::Index { object, index, .. } => {
            walk_expr(object, on_func);
            walk_expr(index, on_func);
        }
        Expr::Conditional { cond, then_branch, else_branch, .. } => {
            walk_expr(cond, on_func);
            walk_expr(then_branch, on_func);
            walk_expr(else_branch, on_func);
        }
        Expr::Array { elements, .. } => {
            for el in elements {
                match el {
                    ArrayElement::Expr(x) | ArrayElement::Spread(x) => walk_expr(x, on_func),
                }
            }
        }
        Expr::Object { props, .. } => {
            for p in props {
                match p {
                    ObjectProp::KeyValue(_, v, _) | ObjectProp::Spread(v) => walk_expr(v, on_func),
                }
            }
        }
        Expr::Assign { value, .. }
        | Expr::CompoundAssign { value, .. }
        | Expr::LogicalAssign { value, .. } => walk_expr(value, on_func),
        Expr::MemberAssign { object, value, .. } => {
            walk_expr(object, on_func);
            walk_expr(value, on_func);
        }
        Expr::IndexAssign { object, index, value, .. } => {
            walk_expr(object, on_func);
            walk_expr(index, on_func);
            walk_expr(value, on_func);
        }
        Expr::ArrowFunction { async_, params, body, .. } => {
            walk_params(params, on_func);
            match body {
                ArrowBody::Expr(x) => walk_expr(x, on_func),
                ArrowBody::Block(b) => walk_stmt(b, on_func),
            }
            on_func(Func::Arrow(async_, body));
        }
        Expr::TemplateLiteral { exprs, .. } => {
            for x in exprs {
                walk_expr(x, on_func);
            }
        }
        Expr::JsxElement { props, children, .. } => {
            for p in props {
                match p {
                    JsxProp::Spread(x) => walk_expr(x, on_func),
                    JsxProp::Attr { value, .. } => {
                        if let JsxAttrValue::Expr(x) = value {
                            walk_expr(x, on_func);
                        }
                    }
                }
            }
            walk_jsx_children(children, on_func);
        }
        Expr::JsxFragment { children, .. } => walk_jsx_children(children, on_func),
        Expr::Literal { .. }
        | Expr::Ident { .. }
        | Expr::PostfixInc { .. }
        | Expr::PostfixDec { .. }
        | Expr::PrefixInc { .. }
        | Expr::PrefixDec { .. }
        | Expr::NativeModuleLoad { .. } => {}
    }
}

fn walk_jsx_children(children: &mut [JsxChild], on_func: &mut dyn FnMut(Func) -> bool) {
    for c in children {
        if let JsxChild::Expr(x) = c {
            walk_expr(x, on_func);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_nested_async_arrows() {
        let span = Span::default();
        let arrow = Expr::ArrowFunction {
            async_: true,
            params: vec![],
            body: ArrowBody::Expr(Box::new(Expr::Literal { value: Literal::Null, span })),
            span,
        };
        let prog = vec![Statement::ExprStmt { expr: arrow, span }];
        let prog = lowered_async_copy(&prog).expect("has an async arrow");
        let Statement::ExprStmt { expr: Expr::ArrowFunction { body: ArrowBody::Block(b), .. }, .. } =
            &prog[0]
        else {
            panic!("arrow body not lowered to a block");
        };
        assert!(matches!(b.as_ref(), Statement::Block { statements, .. }
            if matches!(statements.first(), Some(Statement::Try { .. }))));
    }
}
