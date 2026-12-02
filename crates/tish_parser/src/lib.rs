//! Tish recursive descent parser.

mod parser;

use parser::Parser;

use tishlang_ast::Program;
use tishlang_lexer::Lexer;
pub use tishlang_lexer::LexerOptions;

/// Parse `source`, reading lexer options from the environment (e.g. `TISH_IGNORE_INDENT=1`
/// to ignore indentation syntax). Every backend funnels through here, so the env toggle
/// reaches run/build/dump-ast/fmt/lint/lsp uniformly.
pub fn parse(source: &str) -> Result<Program, String> {
    parse_with_options(source, LexerOptions::from_env())
}

/// Parse with explicit lexer options, bypassing the environment.
///
/// With `LexerOptions { ignore_indent: true }`, indentation is treated as ordinary
/// whitespace and blocks must be brace-delimited — useful for debugging how nested
/// blocks transpile, since fully brace-delimited code parses identically either way.
pub fn parse_with_options(source: &str, options: LexerOptions) -> Result<Program, String> {
    let lexer = Lexer::with_options(source, options);
    let tokens: Result<Vec<_>, _> = lexer.collect();
    let tokens = tokens?;
    let mut parser = Parser::with_offside(&tokens, !options.ignore_indent);
    parser.parse_program()
}

/// Like [`parse`], and also returns the source start `(line, col)` of every statement the parser
/// desugared (destructuring defaults, computed or numeric keys, `?.` chains, switch fall-through,
/// prefix `++obj.x`, …). The AST of such a statement is not the syntax as written, so a tool that
/// prints source back (the formatter) should keep those statements verbatim.
pub fn parse_with_lowered(source: &str) -> Result<(Program, Vec<(usize, usize)>), String> {
    let options = LexerOptions::from_env();
    let lexer = Lexer::with_options(source, options);
    let tokens: Result<Vec<_>, _> = lexer.collect();
    let tokens = tokens?;
    let mut parser = Parser::with_offside(&tokens, !options.ignore_indent);
    let program = parser.parse_program()?;
    Ok((program, parser.take_lowered()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tishlang_ast::{CallArg, Expr, ObjectProp, Statement};

    /// #381: pathologically nested source must return a catchable `Err`, NOT overflow the native
    /// stack and abort the process. Exercises expression nesting (`((((…`), array nesting (`[[[[…`),
    /// and prefix-op nesting (`-!-!…`) — all funnel through the depth-guarded `parse_unary`.
    #[test]
    fn deeply_nested_source_errors_instead_of_aborting() {
        let n = 50_000;
        for (open, close) in [("(", ")"), ("[", "]")] {
            let src = format!("let x = {}1{}", open.repeat(n), close.repeat(n));
            let r = parse(&src);
            assert!(r.is_err(), "{n}× nested {open} should be a catchable Err, not an abort");
            assert!(
                r.unwrap_err().contains("nesting too deep"),
                "expected a depth-limit error"
            );
        }
        let prefix = format!("let x = {}1", "-".repeat(n));
        assert!(parse(&prefix).is_err(), "deep prefix-op chain should error, not abort");
    }

    /// The depth guard must not reject ordinary, modestly-nested code.
    /// JSX attribute names may contain `-` (`aria-hidden`, `data-id`, `stroke-width`), and a
    /// segment may be a keyword (`data-type`). Only touching tokens join: `{n - 1}` in a value
    /// stays subtraction, and a spaced `a - b` is never read as one name.
    #[test]
    fn jsx_hyphenated_attribute_names() {
        let src = r#"let e = <svg aria-hidden="true" stroke-width={2} data-type={t} data-x-y={n - 1} disabled />"#;
        let dbg = format!("{:?}", parse(src).expect("hyphenated JSX attrs parse"));
        for name in ["aria-hidden", "stroke-width", "data-type", "data-x-y", "disabled"] {
            assert!(dbg.contains(&format!("{:?}", name)), "missing attr {name}: {dbg}");
        }
        assert!(dbg.contains("Binary"), "value `n - 1` must stay a subtraction: {dbg}");
        let spaced = parse("let e = <a b - c />").map(|p| format!("{:?}", p));
        assert!(
            !spaced.unwrap_or_default().contains("\"b-c\""),
            "spaced `b - c` must not become one attr name"
        );
    }

    #[test]
    fn normal_nesting_still_parses() {
        assert!(parse("let x = ((((1 + 2))))").is_ok());
        assert!(parse("let y = [[1, 2], [3, [4, [5]]]]").is_ok());
        assert!(parse("fn f() { if (a) { if (b) { return 1 } } }").is_ok());
    }

    /// #244: loose equality `==` / `!=` is rejected uniformly at parse (across every backend), with an
    /// actionable message pointing at the strict form. `===` / `!==` still parse.
    #[test]
    fn loose_equality_is_rejected_at_parse() {
        let eq = parse("let b = 1 == 1").unwrap_err();
        assert!(eq.contains("'=='") && eq.contains("'==='"), "got: {eq}");
        let ne = parse("let b = 1 != 2").unwrap_err();
        assert!(ne.contains("'!='") && ne.contains("'!=='"), "got: {ne}");
        // Rejected wherever an expression is parsed, not just at top level.
        assert!(parse("fn f(x) { if (x == 0) { return 1 } return 0 }").is_err());
        assert!(parse("let y = a != null && a.b").is_err());
        // Strict forms are unaffected.
        assert!(parse("let b = 1 === 1").is_ok());
        assert!(parse("let b = 1 !== 2").is_ok());
        assert!(parse("let y = a !== null && a.b").is_ok());
    }

    /// #428: `async` in expression position parses as an async arrow (paren and single-param forms);
    /// non-async arrows keep `async_: false`.
    #[test]
    fn async_arrow_expressions_parse() {
        use tishlang_ast::Expr;
        let arrow_async = |src: &str| -> bool {
            let p = parse(src).expect("parse");
            let Some(Statement::VarDecl { init: Some(e), .. }) = p.statements.first() else {
                panic!("expected `let x = <arrow>`");
            };
            match e {
                Expr::ArrowFunction { async_, .. } => *async_,
                other => panic!("expected ArrowFunction, got {other:?}"),
            }
        };
        assert!(arrow_async("let f = async () => 1"), "async paren arrow");
        assert!(arrow_async("let g = async x => x + 1"), "async single-param arrow");
        assert!(arrow_async("let h = async (a, b) => a + b"), "async multi-param arrow");
        assert!(!arrow_async("let f = () => 1"), "plain arrow is not async");
        assert!(!arrow_async("let g = x => x"), "plain single-param arrow is not async");
        // `async` not followed by an arrow in expr position is an error, not a silent identifier.
        assert!(parse("let x = async 5").is_err());
    }

    /// #428 (function-expression half): `async function (…) {…}` / named `async function f(…) {…}`
    /// in expression position parse as async ArrowFunctions — anonymous, named, object-property,
    /// and IIFE-operand forms. Non-async function expressions keep `async_: false` (#464).
    #[test]
    fn async_function_expressions_parse() {
        use tishlang_ast::Expr;
        let fn_expr_async = |src: &str| -> bool {
            let p = parse(src).expect("parse");
            let Some(Statement::VarDecl { init: Some(e), .. }) = p.statements.first() else {
                panic!("expected `let x = <fn expr>`");
            };
            match e {
                Expr::ArrowFunction { async_, .. } => *async_,
                other => panic!("expected ArrowFunction, got {other:?}"),
            }
        };
        assert!(fn_expr_async("let f = async function() { return 1 }"), "anonymous");
        assert!(fn_expr_async("let f = async function named(n) { return n }"), "named");
        assert!(!fn_expr_async("let f = function() { return 1 }"), "plain fn expr is not async");
        // Object-property and IIFE-operand positions.
        assert!(parse("let o = { m: async function() { return 1 } }").is_ok());
        assert!(parse("let p = (async function() { return 1 })()").is_ok());
        assert!(parse("let q = (async () => { return 1 })()").is_ok());
        // `async fn => …` stays a single-param arrow with param `fn` (#55 ident-compat) —
        // the function-expression branch requires `(` or an identifier after `function`.
        assert!(parse("let r = async fn => fn").is_ok());
    }

    #[test]
    fn test_async_fn_parse() {
        let program = parse("async fn foo() { }").expect("parse async fn");
        assert_eq!(program.statements.len(), 1);
        if let tishlang_ast::Statement::FunDecl { async_, name, .. } = &program.statements[0] {
            assert!(async_, "expected async function");
            assert_eq!(name.as_ref(), "foo");
        } else {
            panic!("expected FunDecl");
        }
    }

    // #158: a block's span — and the enclosing function's span — must end at the closing `}`, not
    // overrun onto the statement on the following line.
    #[test]
    fn block_and_fn_spans_stop_at_closing_brace() {
        // `}` is on line 3 (1-based); `let after` begins on line 4.
        let program = parse("fn f(a) {\n  let x = a\n}\nlet after = 1\n").expect("parse");
        let Statement::FunDecl { span, body, .. } = &program.statements[0] else {
            panic!("expected FunDecl");
        };
        assert_eq!(span.end.0, 3, "fn span must end on the `}}` line, not the next statement: {span:?}");
        assert_eq!(
            body.span().end.0,
            3,
            "body block span must end on the `}}` line: {:?}",
            body.span()
        );
    }

    #[test]
    fn test_object_literal_shorthand_single() {
        let program = parse("const o = { port }").expect("parse object shorthand");
        assert_eq!(program.statements.len(), 1);
        let stmt = &program.statements[0];
        let init = match stmt {
            Statement::VarDecl {
                init: Some(ref i), ..
            } => i,
            _ => panic!("expected VarDecl with init"),
        };
        let props = match init {
            Expr::Object { ref props, .. } => props,
            _ => panic!("expected Object expr"),
        };
        assert_eq!(props.len(), 1);
        match &props[0] {
            ObjectProp::KeyValue(k, v, _) => {
                assert_eq!(k.as_ref(), "port");
                if let Expr::Ident { ref name, .. } = v {
                    assert_eq!(name.as_ref(), "port");
                } else {
                    panic!("expected Ident value for shorthand");
                }
            }
            _ => panic!("expected KeyValue prop"),
        }
    }

    #[test]
    fn test_object_literal_string_key() {
        let program =
            parse(r#"const o = { "ai-a": 0, human: 1 }"#).expect("parse object with string key");
        assert_eq!(program.statements.len(), 1);
        let stmt = &program.statements[0];
        let init = match stmt {
            Statement::VarDecl {
                init: Some(ref i), ..
            } => i,
            _ => panic!("expected VarDecl with init"),
        };
        let props = match init {
            Expr::Object { ref props, .. } => props,
            _ => panic!("expected Object expr"),
        };
        assert_eq!(props.len(), 2);
        match &props[0] {
            ObjectProp::KeyValue(k, _, _) => assert_eq!(k.as_ref(), "ai-a"),
            _ => panic!("expected KeyValue prop"),
        }
        match &props[1] {
            ObjectProp::KeyValue(k, _, _) => assert_eq!(k.as_ref(), "human"),
            _ => panic!("expected KeyValue prop"),
        }
    }

    #[test]
    fn test_object_literal_shorthand_mixed() {
        let program = parse("const o = { port, x: 1 }").expect("parse mixed object");
        assert_eq!(program.statements.len(), 1);
        let stmt = &program.statements[0];
        let init = match stmt {
            Statement::VarDecl {
                init: Some(ref i), ..
            } => i,
            _ => panic!("expected VarDecl with init"),
        };
        let props = match init {
            Expr::Object { ref props, .. } => props,
            _ => panic!("expected Object expr"),
        };
        assert_eq!(props.len(), 2);
        match &props[0] {
            ObjectProp::KeyValue(k, v, _) => {
                assert_eq!(k.as_ref(), "port");
                if let Expr::Ident { ref name, .. } = v {
                    assert_eq!(name.as_ref(), "port");
                } else {
                    panic!("expected Ident value for shorthand");
                }
            }
            _ => panic!("expected KeyValue prop"),
        }
        match &props[1] {
            ObjectProp::KeyValue(k, v, _) => {
                assert_eq!(k.as_ref(), "x");
                if let Expr::Literal { .. } = v {
                    // x: 1
                } else {
                    panic!("expected Literal for x");
                }
            }
            _ => panic!("expected KeyValue prop"),
        }
    }

    fn unwrap_expr_stmt(program: &tishlang_ast::Program) -> &Expr {
        match program.statements.first() {
            Some(Statement::ExprStmt { expr, .. }) => expr,
            _ => panic!("expected expression statement"),
        }
    }

    #[test]
    fn new_expression_simple_call() {
        let program = parse("new Foo()").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::New { callee, args, .. } => {
                assert!(
                    matches!(callee.as_ref(), Expr::Ident { name, .. } if name.as_ref() == "Foo")
                );
                assert!(args.is_empty());
            }
            _ => panic!("expected New, got {:?}", e),
        }
    }

    #[test]
    fn new_expression_with_args() {
        let program = parse("new Uint8Array(16)").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::New { callee, args, .. } => {
                assert!(
                    matches!(callee.as_ref(), Expr::Ident { name, .. } if name.as_ref() == "Uint8Array")
                );
                assert_eq!(args.len(), 1);
                assert!(matches!(&args[0], CallArg::Expr(Expr::Literal { .. })));
            }
            _ => panic!("expected New"),
        }
    }

    #[test]
    fn new_expression_member_callee() {
        let program = parse("new ns.AudioContext()").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::New { callee, args, .. } => {
                assert!(matches!(
                    callee.as_ref(),
                    Expr::Member { prop: tishlang_ast::MemberProp::Name { name, .. }, .. } if name.as_ref() == "AudioContext"
                ));
                assert!(args.is_empty());
            }
            _ => panic!("expected New"),
        }
    }

    #[test]
    fn new_expression_chained_new() {
        let program = parse("new new Date()").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::New { callee, args, .. } => {
                assert!(args.is_empty());
                match callee.as_ref() {
                    Expr::New {
                        callee: inner,
                        args: inner_args,
                        ..
                    } => {
                        assert!(
                            matches!(inner.as_ref(), Expr::Ident { name, .. } if name.as_ref() == "Date")
                        );
                        assert!(inner_args.is_empty());
                    }
                    _ => panic!("expected nested New"),
                }
            }
            _ => panic!("expected New"),
        }
    }

    #[test]
    fn new_then_member_access() {
        let program = parse("new Foo().bar").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::Member {
                object,
                prop: tishlang_ast::MemberProp::Name { name, .. },
                ..
            } => {
                assert_eq!(name.as_ref(), "bar");
                match object.as_ref() {
                    Expr::New { callee, args, .. } => {
                        assert!(
                            matches!(callee.as_ref(), Expr::Ident { name, .. } if name.as_ref() == "Foo")
                        );
                        assert!(args.is_empty());
                    }
                    _ => panic!("expected New object"),
                }
            }
            _ => panic!("expected Member"),
        }
    }

    #[test]
    fn new_with_spread_arg() {
        let program = parse("new Foo(...xs)").expect("parse");
        let e = unwrap_expr_stmt(&program);
        match e {
            Expr::New { args, .. } => {
                assert!(
                    matches!(&args[0], CallArg::Spread(Expr::Ident { name, .. }) if name.as_ref() == "xs")
                );
            }
            _ => panic!("expected New"),
        }
    }

    #[test]
    fn stdlib_builtins_d_tish_parses() {
        const SRC: &str = include_str!("../../../stdlib/builtins.d.tish");
        parse(SRC).expect("stdlib/builtins.d.tish should parse");
    }

    #[test]
    fn for_empty_head_parses() {
        let src = r#"fn f() {
  for (;;)
    const x = 1
}"#;
        let program = parse(src).expect("for (;;)");
        let body = match &program.statements[0] {
            Statement::FunDecl { body, .. } => body,
            _ => panic!("expected fn"),
        };
        let stmts = match body.as_ref() {
            Statement::Block { statements, .. } => statements,
            _ => panic!("expected block body"),
        };
        assert!(
            matches!(
                stmts.iter().find(|s| matches!(s, Statement::For { .. })),
                Some(Statement::For {
                    init: None,
                    cond: None,
                    update: None,
                    ..
                })
            ),
            "expected for (;;)"
        );
    }

    #[test]
    fn brace_function_body_does_not_nest_block_around_first_let() {
        let src = "fn h() {\n  let a = 1\n  let b = 2\n}\n";
        let program = parse(src).expect("parse");
        let body = match &program.statements[0] {
            Statement::FunDecl { body, .. } => body,
            _ => panic!("expected fn"),
        };
        let stmts = match body.as_ref() {
            Statement::Block { statements, .. } => statements,
            _ => panic!("expected block body"),
        };
        assert_eq!(
            stmts.len(),
            2,
            "expected two top-level lets in fn body, not Block(let) + let — got {stmts:?}"
        );
        assert!(matches!(stmts[0], Statement::VarDecl { .. }));
        assert!(matches!(stmts[1], Statement::VarDecl { .. }));
    }

    #[test]
    fn member_access_allows_type_property_name() {
        let src = "fn f() {\n  const label = 0\n  label.type = \"button\"\n}\n";
        parse(src).expect("label.type should parse: `type` is a keyword but valid after `.`");
    }

    #[test]
    fn brace_block_stmt_then_const_then_if_are_siblings() {
        let src = "fn g() {\n  f()\n  const x = 1\n  if (x) {\n    f()\n  }\n}\n";
        let program = parse(src).expect("parse");
        let body = match &program.statements[0] {
            Statement::FunDecl { body, .. } => body,
            _ => panic!("expected fn"),
        };
        let stmts = match body.as_ref() {
            Statement::Block { statements, .. } => statements,
            _ => panic!("expected block body"),
        };
        assert_eq!(
            stmts.len(),
            3,
            "expected expr; const; if as siblings — got {stmts:?}"
        );
        assert!(matches!(stmts[0], Statement::ExprStmt { .. }));
        assert!(matches!(stmts[1], Statement::VarDecl { .. }));
        assert!(matches!(stmts[2], Statement::If { .. }));
    }

    #[test]
    fn ignore_indent_parses_brace_blocks_identically() {
        // Fully brace-delimited code: braces are authoritative, indentation is decoration.
        // Ignoring indentation must therefore produce an identical AST.
        let src = "fn f() {\n  let a = 1\n  if (a) {\n    let b = 2\n    g(b)\n  }\n}\n";
        let normal = parse(src).expect("parse (indentation significant)");
        let ignored = parse_with_options(src, LexerOptions { ignore_indent: true })
            .expect("parse (indentation ignored)");
        assert_eq!(
            format!("{normal:#?}"),
            format!("{ignored:#?}"),
            "brace-delimited code must parse identically with indentation ignored"
        );
    }

    #[test]
    fn offside_rule_makes_indented_body_a_block() {
        // #779: a braceless body on the following, deeper-indented lines is a block that ends at
        // the dedent; with indentation ignored only the first statement is the body (JS-style).
        let src = "if (x)\n  a()\n  b()\nc()\n";

        let normal = parse(src).expect("parse normal");
        assert_eq!(normal.statements.len(), 2, "if + c(): {:?}", normal.statements);
        match &normal.statements[0] {
            Statement::If { then_branch, .. } => match then_branch.as_ref() {
                Statement::Block { statements, .. } => assert_eq!(statements.len(), 2),
                other => panic!("expected a Block body, got {other:?}"),
            },
            other => panic!("expected If, got {other:?}"),
        }

        let ignored = parse_with_options(src, LexerOptions { ignore_indent: true })
            .expect("parse ignored");
        assert_eq!(ignored.statements.len(), 3, "if a(); b(); c(): {:?}", ignored.statements);
    }

    #[test]
    fn offside_rule_ignores_continuation_lines_and_brackets() {
        // Indentation inside (), [], {} and on continuation lines never opens or closes a block.
        let src = "fn f()\n  let o = {\n      a: 1,\n    b: [\n  2]\n  }\n  g(o,\n        1)\nh()\n";
        let p = parse(src).expect("parse");
        assert_eq!(p.statements.len(), 2, "fn + h(): {:?}", p.statements);
    }

    #[test]
    fn leading_indent_without_header_is_not_a_block() {
        let p = parse("  a()\nb()\n").expect("parse");
        assert!(p.statements.iter().all(|s| matches!(s, Statement::ExprStmt { .. })));
    }

    /// `(…)` in a type is a group unless `=>` follows: `(A | B)[]` is an array of a union,
    /// `((T) => R)?` an optional function, `(T) => R` and `() => R` stay function types. Object
    /// types accept quoted keys, for names that are keywords (`"function": …`).
    #[test]
    fn grouped_types_and_quoted_object_type_keys() {
        use tishlang_ast::TypeAnnotation as T;
        let alias = |src: &str| match parse(src).expect("parses").statements.into_iter().next() {
            Some(Statement::TypeAlias { ty, .. }) => ty,
            other => panic!("expected a type alias, got {other:?}"),
        };
        assert!(matches!(alias("type A = (string | number)[]"), T::Array(inner) if matches!(*inner, T::Union(_))));
        match alias("type B = ((string) => void)?") {
            T::Union(items) => assert!(matches!(items[0], T::Function { .. }), "{items:?}"),
            other => panic!("expected an optional function, got {other:?}"),
        }
        assert!(matches!(alias("type C = (string) => void"), T::Function { .. }));
        assert!(matches!(alias("type D = () => number"), T::Function { .. }));
        assert!(matches!(alias("type E = (a, b) => number"), T::Function { .. }));
        match alias("type F = { \"function\": { name: string }, type: string, declare: number }") {
            T::Object(fields) => {
                let names: Vec<&str> = fields.iter().map(|f| f.0.as_ref()).collect();
                assert_eq!(names, ["function", "type", "declare"]);
            }
            other => panic!("expected an object type, got {other:?}"),
        }
    }
}
