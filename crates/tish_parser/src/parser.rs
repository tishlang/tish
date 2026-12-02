//! Recursive descent parser for Tish.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Macro to generate single-operator binary parsing functions.
/// Reduces boilerplate for Or, And, BitOr, BitXor, BitAnd parsers.
macro_rules! binary_single_op {
    ($name:ident, $next:ident, $token:ident, $op:expr) => {
        fn $name(&mut self) -> Result<Expr, String> {
            let mut left = self.$next()?;
            while matches!(self.peek_kind(), Some(TokenKind::$token)) {
                self.advance();
                let right = self.$next()?;
                let start = expr_span(&left).start;
                let end = expr_span(&right).end;
                left = Expr::Binary {
                    left: Box::new(left),
                    op: $op,
                    right: Box::new(right),
                    span: Span { start, end },
                };
            }
            Ok(left)
        }
    };
}

/// Macro for multi-operator binary parsing with a match block.
macro_rules! binary_multi_op {
    ($name:ident, $next:ident, $( $token:ident => $op:expr ),+ $(,)?) => {
        fn $name(&mut self) -> Result<Expr, String> {
            let mut left = self.$next()?;
            loop {
                let op = match self.peek_kind() {
                    $( Some(TokenKind::$token) => $op, )+
                    _ => break,
                };
                self.advance();
                let right = self.$next()?;
                let start = expr_span(&left).start;
                let end = expr_span(&right).end;
                left = Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                    span: Span { start, end },
                };
            }
            Ok(left)
        }
    };
}

use tishlang_ast::{
    ArrayElement, ArrowBody, BinOp, CallArg, CompoundOp, DestructElement, DestructPattern,
    DestructProp, ExportDeclaration, Expr, FunParam, ImportSpecifier, JsxAttrValue, JsxChild,
    JsxProp, Literal, LogicalAssignOp, MemberProp, ObjectProp, Program, Span, Statement,
    TypeAnnotation, TypeLiteral, TypedParam, UnaryOp,
};
use tishlang_lexer::{Token, TokenKind};

/// Mangle a generic instantiation `base<args>` into a Rust-ident-safe alias name (`Box__number`).
fn mangle_generic(base: &str, args: &[TypeAnnotation]) -> String {
    let parts: Vec<String> = args.iter().map(mangle_type).collect();
    format!("{}__{}", base, parts.join("_"))
}

fn mangle_type(t: &TypeAnnotation) -> String {
    match t {
        TypeAnnotation::Simple(s, _) => s.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect(),
        TypeAnnotation::Array(inner) => format!("{}Arr", mangle_type(inner)),
        TypeAnnotation::Tuple(es) => {
            format!("Tup{}", es.iter().map(mangle_type).collect::<Vec<_>>().join(""))
        }
        TypeAnnotation::Object(_) => "Obj".to_string(),
        TypeAnnotation::Union(_) => "Un".to_string(),
        TypeAnnotation::Intersection(_) => "Is".to_string(),
        TypeAnnotation::Function { .. } => "Fn".to_string(),
        TypeAnnotation::Literal(_) => "Lit".to_string(),
        TypeAnnotation::Generic(g) => mangle_generic(&g.name, &g.args),
    }
}

/// Substitute generic type parameters with their concrete arguments throughout a type body.
fn subst_type(t: &TypeAnnotation, map: &HashMap<&str, &TypeAnnotation>) -> TypeAnnotation {
    match t {
        TypeAnnotation::Simple(s, _) => map
            .get(s.as_ref())
            .map(|rep| (*rep).clone())
            .unwrap_or_else(|| t.clone()),
        TypeAnnotation::Array(inner) => TypeAnnotation::Array(Box::new(subst_type(inner, map))),
        TypeAnnotation::Object(fields) => TypeAnnotation::Object(
            fields.iter().map(|(k, v)| (k.clone(), subst_type(v, map))).collect(),
        ),
        TypeAnnotation::Tuple(es) => {
            TypeAnnotation::Tuple(es.iter().map(|e| subst_type(e, map)).collect())
        }
        TypeAnnotation::Union(es) => {
            TypeAnnotation::Union(es.iter().map(|e| subst_type(e, map)).collect())
        }
        TypeAnnotation::Intersection(es) => {
            TypeAnnotation::Intersection(es.iter().map(|e| subst_type(e, map)).collect())
        }
        TypeAnnotation::Function { params, returns } => TypeAnnotation::Function {
            params: params.iter().map(|p| subst_type(p, map)).collect(),
            returns: Box::new(subst_type(returns, map)),
        },
        TypeAnnotation::Literal(_) => t.clone(),
        TypeAnnotation::Generic(g) => TypeAnnotation::Generic(Box::new(tishlang_ast::GenericRef {
            name: g.name.clone(),
            args: g.args.iter().map(|a| subst_type(a, map)).collect(),
            span: g.span,
        })),
    }
}

pub struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    /// Outstanding `>` owed to enclosing generic-arg lists after a `>>` (`Shr`) token was split,
    /// so nested `Array<Array<T>>` closes correctly (tish lexes `>>` as one token).
    gt_debt: u32,
    /// Generic `type`/`interface` decls (`type Box<T> = …`) → (type-param names, body), for
    /// monomorphizing a reference `Box<number>` into a concrete native struct.
    generic_aliases: HashMap<String, (Vec<Arc<str>>, TypeAnnotation)>,
    /// Synthetic specialized aliases (e.g. `type Box__number = { value: number }`) generated for
    /// each distinct `Generic<Args>` reference; appended to the program at the end.
    generic_specializations: Vec<Statement>,
    /// Names of specializations already generated (dedup).
    generic_done: HashSet<String>,
    /// Current recursion depth of the expression/statement descent, bounded by [`MAX_PARSE_DEPTH`] so
    /// pathologically nested untrusted source (`((((…`, `[[[[…`, `{{{{…`, `-!-!…`) returns a CATCHABLE
    /// parse error instead of overflowing the native stack and aborting the whole process (#381).
    depth: usize,
    /// Off-side rule for braceless blocks (#779): a body that starts on a new line indented deeper
    /// than its header is a block that ends at the first line indented less than the body.
    /// Off under `TISH_IGNORE_INDENT` (blocks are then brace-only).
    offside: bool,
    /// Token index where the innermost statement being parsed starts (its header line's indent is
    /// what an indented body must exceed).
    stmt_start: usize,
    /// Destructuring defaults (`{ a = 1 }`, `[x = 0]`) met while parsing patterns, waiting for the
    /// enclosing declaration / parameter list / loop to bind them (#785). Stack discipline: each
    /// consumer marks the length before its pattern and takes everything pushed after it.
    pending_defaults: Vec<PendingDefault>,
    /// Counter for parser-generated temporaries (`__tish_d0`, …).
    tmp_counter: usize,
    /// Source start of every statement whose AST is a desugaring rather than the syntax as written
    /// (destructuring defaults, computed keys, `?.` chains, switch fall-through, …). Tooling that
    /// prints source back (the formatter) keeps those statements verbatim.
    lowered: Vec<(usize, usize)>,
}

/// One destructuring default: the pattern bound `temp` in place of `target`; afterwards
/// `target = temp ?? default` is bound, then the defaults nested inside `target` (`after`).
#[derive(Debug, Clone)]
struct PendingDefault {
    target: DestructElement,
    temp: Arc<str>,
    span: Span,
    default: Expr,
    after: Vec<PendingDefault>,
}

/// Maximum expression/statement nesting the parser will descend before returning a catchable error.
/// Deep enough for any realistic hand-written or generated source; shallow enough that the descent
/// stays well within the OS thread stack. Mirrors `MAX_JSON_DEPTH` in the JSON parser.
const MAX_PARSE_DEPTH: usize = 1024;

/// Stack that must remain before descending one more level, or `stacker` switches to a fresh
/// segment of [`STACK_GROW`] bytes. One nesting level (the whole precedence chain from
/// `parse_expr` down to `parse_primary`) takes ~80 KB of stack in an unoptimized build, so the
/// red zone must exceed that or a level can run off the end before the next check.
const STACK_RED_ZONE: usize = 256 * 1024;
const STACK_GROW: usize = 2 * 1024 * 1024;

impl<'a> Parser<'a> {
    /// A parser with the off-side rule (indentation blocks) on or off.
    pub fn with_offside(tokens: &'a [Token], offside: bool) -> Self {
        Self {
            tokens,
            pos: 0,
            gt_debt: 0,
            generic_aliases: HashMap::new(),
            generic_specializations: Vec::new(),
            generic_done: HashSet::new(),
            depth: 0,
            offside,
            stmt_start: 0,
            pending_defaults: Vec::new(),
            tmp_counter: 0,
            lowered: Vec::new(),
        }
    }

    /// Record that the statement being parsed was desugared (see [`Parser::lowered`]).
    fn mark_lowered(&mut self) {
        if let Some(t) = self.tokens.get(self.stmt_start) {
            if self.lowered.last() != Some(&t.span.start) {
                self.lowered.push(t.span.start);
            }
        }
    }

    /// Source starts of the statements that were desugared while parsing.
    pub fn take_lowered(&mut self) -> Vec<(usize, usize)> {
        std::mem::take(&mut self.lowered)
    }

    /// A fresh parser-generated binding name (never a valid user identifier collision in practice).
    fn fresh_temp(&mut self, kind: &str) -> Arc<str> {
        self.mark_lowered();
        let n = self.tmp_counter;
        self.tmp_counter += 1;
        Arc::from(format!("__tish_{kind}{n}").as_str())
    }

    /// The statements that bind destructuring defaults (#785): `target = temp ?? default` for each,
    /// in source order, each followed by the defaults nested inside its target. A default applies
    /// when the value is `null` (Tish has no `undefined`) or missing.
    fn default_bindings(recs: Vec<PendingDefault>, mutable: bool, out: &mut Vec<Statement>) {
        for r in recs {
            let span = r.span;
            let init = Expr::NullishCoalesce {
                left: Box::new(Expr::Ident { name: r.temp, span }),
                right: Box::new(r.default),
                span,
            };
            match r.target {
                DestructElement::Ident(name, name_span) => out.push(Statement::VarDecl {
                    name,
                    name_span,
                    mutable,
                    type_ann: None,
                    init: Some(init),
                    span,
                }),
                DestructElement::Pattern(p) => out.push(Statement::VarDeclDestructure {
                    pattern: *p,
                    mutable,
                    init,
                    span,
                }),
                DestructElement::Rest(..) => {}
            }
            Self::default_bindings(r.after, mutable, out);
        }
    }

    /// Parse an optional `= default` after a pattern element. When present the element binds a
    /// fresh temporary instead, and the default is queued (with the defaults that were queued while
    /// parsing a nested target, which must bind after it). `mark` is the queue length before the
    /// element was parsed.
    fn element_default(&mut self, elem: DestructElement, mark: usize) -> Result<DestructElement, String> {
        if !matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            return Ok(elem);
        }
        let start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
        self.advance(); // =
        let after = self.pending_defaults.split_off(mark);
        let default = self.parse_expr()?;
        let span = Span { start, end: default.span().end };
        let temp = self.fresh_temp("d");
        self.pending_defaults.push(PendingDefault {
            target: elem,
            temp: Arc::clone(&temp),
            span,
            default,
            after,
        });
        Ok(DestructElement::Ident(temp, span))
    }

    /// Whether `t` can be a property name after `.`/`?.` or an object key: any IdentifierName,
    /// reserved words included (ES5+, #781). Keyword tokens carry their spelling in `literal`.
    fn is_identifier_name_token(t: &Token) -> bool {
        match t.kind {
            TokenKind::Ident => true,
            _ => t
                .literal
                .as_deref()
                .is_some_and(|l| TokenKind::keyword_or_ident(l) == t.kind),
        }
    }

    /// ToString of a numeric object key: integers print without a fraction, others in shortest
    /// round-trip form (`1.50` → `"1.5"`).
    fn number_key(n: f64) -> String {
        if n == 0.0 {
            "0".to_string()
        } else if n.fract() == 0.0 && n.abs() < 1e21 {
            format!("{}", n as i128)
        } else {
            format!("{}", n)
        }
    }

    /// Prepend statements to a body (wrapping a non-block body in a block).
    fn prepend_param_defaults_stmts(body: Statement, mut pre: Vec<Statement>) -> Statement {
        match body {
            Statement::Block { mut statements, span } => {
                pre.append(&mut statements);
                Statement::Block { statements: pre, span }
            }
            other => {
                let span = other.span();
                pre.push(other);
                Statement::Block { statements: pre, span }
            }
        }
    }

    /// Wrap a function body so it first binds the destructuring defaults of its parameters.
    fn prepend_param_defaults(body: Statement, recs: Vec<PendingDefault>) -> Statement {
        if recs.is_empty() {
            return body;
        }
        let mut pre = Vec::new();
        Self::default_bindings(recs, true, &mut pre);
        match body {
            Statement::Block { mut statements, span } => {
                pre.append(&mut statements);
                Statement::Block { statements: pre, span }
            }
            other => {
                let span = other.span();
                pre.push(other);
                Statement::Block { statements: pre, span }
            }
        }
    }

    /// Whether token `i` is the first token on its line (a token that ends a multi-line template
    /// doesn't make the next token line-initial).
    fn starts_line(&self, i: usize) -> bool {
        match (i.checked_sub(1).and_then(|p| self.tokens.get(p)), self.tokens.get(i)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(prev), Some(t)) => prev.span.end.0 < t.span.start.0,
        }
    }

    /// Column of the first token on the line where token `i` starts (its indentation).
    fn line_indent(&self, mut i: usize) -> usize {
        while i > 0 && !self.starts_line(i) {
            i -= 1;
        }
        self.tokens.get(i).map(|t| t.span.start.1).unwrap_or(1)
    }

    /// Column of a braceless indented body starting at the current token: it must begin a new
    /// line indented deeper than the line where the enclosing statement's header starts.
    fn offside_body_col(&self) -> Option<usize> {
        if !self.offside || self.pos == 0 || !self.starts_line(self.pos) {
            return None;
        }
        let tok = self.peek()?;
        if matches!(tok.kind, TokenKind::LBrace | TokenKind::RBrace) {
            return None;
        }
        let header = self.line_indent(self.stmt_start.min(self.pos - 1));
        (tok.span.start.1 > header).then_some(tok.span.start.1)
    }

    /// An indented block (#779): statements while each line starts at column `col` or deeper;
    /// ends at a line indented less (the dedent), a `}` or EOF.
    fn parse_indented_block(&mut self, col: usize) -> Result<Statement, String> {
        let span_start = self.peek().ok_or("Unexpected EOF")?.span.start;
        let mut statements = Vec::with_capacity(4);
        loop {
            match self.peek() {
                None => break,
                Some(t) if t.kind == TokenKind::RBrace => break,
                Some(t) if self.starts_line(self.pos) && t.span.start.1 < col => break,
                Some(t) if matches!(t.kind, TokenKind::Dedent | TokenKind::Indent) => {
                    self.advance();
                }
                Some(_) => statements.push(self.parse_statement()?),
            }
        }
        let end = statements.last().map(|s| s.span().end).unwrap_or(span_start);
        Ok(Statement::Block {
            statements,
            span: Span { start: span_start, end },
        })
    }

    /// Enter one level of recursive descent. Returns a catchable `Err` (never a panic/abort) once the
    /// nesting exceeds [`MAX_PARSE_DEPTH`]. Pair every `Ok(())` return with a matching `self.depth -=
    /// 1` on the way out (the `parse_unary`/`parse_statement` wrappers do this unconditionally). #381
    fn enter_depth(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err(format!(
                "parse error: nesting too deep (exceeded {} levels)",
                MAX_PARSE_DEPTH
            ));
        }
        Ok(())
    }

    /// Close one generic-arg `>`: use a previously-split `>>` debt, consume a `>`, or split a
    /// `>>` (consuming it and owing one `>` to the parent). Returns false if there's no closer.
    fn try_close_angle(&mut self) -> bool {
        if self.gt_debt > 0 {
            self.gt_debt -= 1;
            return true;
        }
        match self.peek_kind() {
            Some(TokenKind::Gt) => {
                self.advance();
                true
            }
            Some(TokenKind::Shr) => {
                self.advance();
                self.gt_debt += 1;
                true
            }
            Some(TokenKind::UShr) => {
                // `>>>` closing three generic args, e.g. `Foo<Bar<Baz<T>>>`.
                self.advance();
                self.gt_debt += 2;
                true
            }
            _ => false,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_kind(&self) -> Option<TokenKind> {
        self.peek().map(|t| t.kind)
    }

    /// Kind of the token `n` positions past the current one (`peek_ahead_kind(0)` == `peek_kind`).
    fn peek_ahead_kind(&self, n: usize) -> Option<TokenKind> {
        self.tokens.get(self.pos + n).map(|t| t.kind)
    }

    fn advance(&mut self) -> Option<&Token> {
        let t = self.tokens.get(self.pos);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn expect(&mut self, kind: TokenKind) -> Result<&Token, String> {
        let t = self
            .advance()
            .ok_or_else(|| format!("Expected {:?}, got EOF", kind))?;
        if t.kind == kind {
            Ok(t)
        } else {
            Err(format!(
                "Expected {:?}, got {:?} at {:?}",
                kind, t.kind, t.span
            ))
        }
    }

    /// After `.` / `?.`, allow contextual keywords as member names. In JS any `IdentifierName`
    /// (including reserved words) is a valid property name — `arr.of`, `x.as`, `o.in`, `o.type` —
    /// but the lexer emits dedicated keyword tokens for these, so they must be accepted explicitly
    /// here. (`TypedArray.of` is the motivating case.) See `docs/js-emit-philosophy.md`.
    fn expect_ident_or_type_member_name(&mut self) -> Result<&Token, String> {
        // Any IdentifierName, reserved words included: `p.catch(f)`, `Symbol.for(k)`,
        // `mod.default`, `set.delete(x)` (#40, #781).
        match self.peek() {
            Some(t) if Self::is_identifier_name_token(t) => Ok(self.advance().expect("peeked")),
            other => Err(format!(
                "Expected property name after `.` or `?.`, got {:?}",
                other.map(|t| t.kind)
            )),
        }
    }

    /// Accept a plain identifier, or the contextual keywords `fn` / `type` used as an
    /// identifier. JS treats `fn` as an ordinary identifier and `type` as only contextually
    /// reserved, so both are valid binding / parameter names and value references (issue #55).
    /// All three carry their spelling in `.literal`. Statement-leading `fn` / `type`
    /// (function declarations / type aliases) are matched earlier in `parse_statement`, so this
    /// only fires in identifier positions.
    fn expect_identifier_name(&mut self) -> Result<&Token, String> {
        let t = self
            .advance()
            .ok_or_else(|| "Expected identifier, got EOF".to_string())?;
        if matches!(
            t.kind,
            TokenKind::Ident | TokenKind::Fn | TokenKind::Type
        ) {
            Ok(t)
        } else {
            Err(format!("Expected Ident, got {:?} at {:?}", t.kind, t.span))
        }
    }

    fn span_end(&self, start: (usize, usize)) -> Span {
        let end = self.peek().map(|t| t.span.start).unwrap_or(start);
        Span { start, end }
    }

    pub fn parse_program(&mut self) -> Result<Program, String> {
        let mut statements = Vec::with_capacity(8);
        while self.peek_kind().is_some() {
            if matches!(self.peek_kind(), Some(TokenKind::Dedent)) {
                self.advance();
                continue;
            }
            statements.push(self.parse_statement()?);
        }
        // Prepend the synthetic monomorphized aliases (`type Box__number = …`) so they're declared
        // before any use, for alias resolution + native struct emission.
        if !self.generic_specializations.is_empty() {
            let mut out = std::mem::take(&mut self.generic_specializations);
            out.append(&mut statements);
            statements = out;
        }
        Ok(Program { statements })
    }

    /// Depth-guarded wrapper (#381): bounds block/statement nesting (`{{{{…`, `if(x){if(x){…`) so a
    /// crafted deeply-nested program returns a catchable error instead of a stack-overflow abort.
    fn parse_statement(&mut self) -> Result<Statement, String> {
        self.enter_depth()?;
        let outer_start = std::mem::replace(&mut self.stmt_start, self.pos);
        let r = stacker::maybe_grow(STACK_RED_ZONE, STACK_GROW, || self.parse_statement_inner());
        self.stmt_start = outer_start;
        self.depth -= 1;
        r
    }

    fn parse_statement_inner(&mut self) -> Result<Statement, String> {
        let kind = self.peek_kind().ok_or("Unexpected EOF")?;
        let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));

        let stmt = match kind {
            TokenKind::LBrace | TokenKind::Indent => self.parse_block()?,
            TokenKind::Let => self.parse_var_decl(true)?,
            TokenKind::Const => self.parse_var_decl(false)?,
            TokenKind::Async => {
                self.advance(); // consume 'async'
                self.parse_fun_decl(true)? // parse_fun_decl expects 'fn' next
            }
            TokenKind::Fn => self.parse_fun_decl(false)?,
            TokenKind::If => self.parse_if()?,
            TokenKind::While => self.parse_while()?,
            TokenKind::For => self.parse_for()?,
            TokenKind::Return => self.parse_return()?,
            TokenKind::Switch => self.parse_switch()?,
            TokenKind::Do => self.parse_do_while()?,
            TokenKind::Throw => self.parse_throw()?,
            TokenKind::Try => self.parse_try()?,
            TokenKind::Break => {
                self.advance();
                let span_end = self.peek().map(|t| t.span.end).unwrap_or(span_start);
                Statement::Break {
                    span: Span {
                        start: span_start,
                        end: span_end,
                    },
                }
            }
            TokenKind::Continue => {
                self.advance();
                let span_end = self.peek().map(|t| t.span.end).unwrap_or(span_start);
                Statement::Continue {
                    span: Span {
                        start: span_start,
                        end: span_end,
                    },
                }
            }
            TokenKind::Import => self.parse_import()?,
            TokenKind::Export => self.parse_export()?,
            TokenKind::Type => self.parse_type_alias()?,
            TokenKind::Declare => self.parse_declare()?,
            TokenKind::Interface => self.parse_interface()?,
            _ => {
                let expr = self.parse_expr()?;
                let span_end = expr.span().end;
                Statement::ExprStmt {
                    expr,
                    span: Span {
                        start: span_start,
                        end: span_end,
                    },
                }
            }
        };

        // Optional semicolon
        if matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
            self.advance();
        }

        Ok(stmt)
    }

    fn parse_block_or_statement(&mut self) -> Result<Statement, String> {
        if matches!(self.peek_kind(), Some(TokenKind::LBrace))
            || matches!(self.peek_kind(), Some(TokenKind::Indent))
        {
            return self.parse_block();
        }
        if let Some(col) = self.offside_body_col() {
            return self.parse_indented_block(col);
        }
        self.parse_statement()
    }

    fn parse_block(&mut self) -> Result<Statement, String> {
        let span_start = self.peek().ok_or("Unexpected EOF")?.span.start;

        let opened_with_brace = matches!(self.peek_kind(), Some(TokenKind::LBrace));
        if !opened_with_brace && !matches!(self.peek_kind(), Some(TokenKind::Indent)) {
            if let Some(col) = self.offside_body_col() {
                return self.parse_indented_block(col);
            }
        }
        if opened_with_brace {
            self.advance(); // {
                            // After `{`, the lexer often emits `Indent` for the first indented line of the body.
                            // `parse_statement` treats a leading `Indent` as starting a *nested* indent-block, so
                            // without consuming this token we get `Block { Block { let ... } ; ... }` and the first
                            // `let`/`const` is scoped too narrowly (JS ReferenceError). This indent is layout for
                            // *this* brace block, not an inner block.
            if matches!(self.peek_kind(), Some(TokenKind::Indent)) {
                self.advance();
            }
        } else if matches!(self.peek_kind(), Some(TokenKind::Indent)) {
            self.advance(); // Indent
        }

        let mut statements = Vec::with_capacity(4);
        loop {
            if matches!(self.peek_kind(), Some(TokenKind::RBrace))
                || matches!(self.peek_kind(), Some(TokenKind::Dedent))
                || self.peek_kind().is_none()
            {
                break;
            }
            statements.push(self.parse_statement()?);
        }

        // Block ends at its CLOSING `}`/`Dedent`. Capture that token's end BEFORE advancing past it:
        // reading `self.peek()` *after* the advance pointed at the NEXT token, overrunning the block
        // span onto the following statement — so a cursor on the line after `}` was still "inside"
        // the block and completion offered the body's params/locals there (#158). Fall back to the
        // last inner statement's end for an unterminated block at EOF, else the block start.
        let mut closer_end: Option<(usize, usize)> = None;
        if matches!(
            self.peek_kind(),
            Some(TokenKind::RBrace | TokenKind::Dedent)
        ) {
            closer_end = self.peek().map(|t| t.span.end);
            self.advance();
        }
        let last_end = statements.last().map(|s| s.span().end);
        let end = closer_end.or(last_end).unwrap_or(span_start);

        Ok(Statement::Block {
            statements,
            span: Span {
                start: span_start,
                end,
            },
        })
    }

    fn parse_var_decl(&mut self, mutable: bool) -> Result<Statement, String> {
        let span_start = if mutable {
            self.expect(TokenKind::Let)?.span.start
        } else {
            self.expect(TokenKind::Const)?.span.start
        };

        // First declarator keeps the `let`/`const`-anchored span (single-decl is
        // the overwhelmingly common case and stays byte-identical to before).
        let first = self.parse_one_declarator(mutable, span_start)?;
        if !matches!(self.peek_kind(), Some(TokenKind::Comma)) {
            return Ok(first);
        }

        // Comma-separated declarators: `let a = 1, b = 2, c`. Each lowers to its
        // own VarDecl inside a transparent `Multi` group (no new scope), so it
        // composes anywhere a single statement is expected (incl. `for` init).
        let mut statements = vec![first];
        while matches!(self.peek_kind(), Some(TokenKind::Comma)) {
            self.advance(); // consume ','
            let decl_start = self.peek().map(|t| t.span.start).unwrap_or(span_start);
            statements.push(self.parse_one_declarator(mutable, decl_start)?);
        }
        Ok(Statement::Multi {
            statements,
            span: self.span_end(span_start),
        })
    }

    /// Parse one declarator — `ident[: Type] [= init]` or `pattern = init` — into
    /// its own statement. The leading `let`/`const` keyword is consumed by the
    /// caller; `span_start` anchors this declarator's span.
    fn parse_one_declarator(
        &mut self,
        mutable: bool,
        span_start: (usize, usize),
    ) -> Result<Statement, String> {
        // Destructuring pattern declarator.
        if matches!(
            self.peek_kind(),
            Some(TokenKind::LBracket) | Some(TokenKind::LBrace)
        ) {
            let mark = self.pending_defaults.len();
            let pattern = self.parse_destruct_pattern()?;
            let recs = self.pending_defaults.split_off(mark);
            self.expect(TokenKind::Assign)?;
            let init = self.parse_expr()?;
            let decl = Statement::VarDeclDestructure {
                pattern,
                mutable,
                init,
                span: self.span_end(span_start),
            };
            if recs.is_empty() {
                return Ok(decl);
            }
            // `let { a = 1 } = o` → `let { a: t } = o; let a = t ?? 1` (#785)
            let span = decl.span();
            let mut statements = vec![decl];
            Self::default_bindings(recs, mutable, &mut statements);
            return Ok(Statement::Multi { statements, span });
        }

        let name_tok = self.expect_identifier_name()?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected identifier")?;

        // Optional type annotation: `: Type`
        let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance(); // consume :
            Some(self.parse_type_annotation()?)
        } else {
            None
        };

        let init = if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::VarDecl {
            name,
            name_span,
            mutable,
            type_ann,
            init,
            span: self.span_end(span_start),
        })
    }

    fn parse_destruct_pattern(&mut self) -> Result<DestructPattern, String> {
        match self.peek_kind() {
            Some(TokenKind::LBracket) => self.parse_array_destruct_pattern(),
            Some(TokenKind::LBrace) => self.parse_object_destruct_pattern(),
            _ => Err("Expected destructuring pattern".to_string()),
        }
    }

    fn parse_array_destruct_pattern(&mut self) -> Result<DestructPattern, String> {
        self.expect(TokenKind::LBracket)?;
        let mut elements = Vec::new();

        while !matches!(self.peek_kind(), Some(TokenKind::RBracket)) {
            // Handle holes (elision): [a, , b]
            if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                elements.push(None);
                self.advance();
                continue;
            }

            // Rest element: ...rest
            if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                self.advance();
                let name_tok = self.expect(TokenKind::Ident)?;
                let name_span = Span {
                    start: name_tok.span.start,
                    end: name_tok.span.end,
                };
                let name = name_tok.literal.clone().ok_or("Expected identifier")?;
                elements.push(Some(DestructElement::Rest(name, name_span)));
                break;
            }

            // Nested pattern or identifier, with an optional `= default` (#785)
            let mark = self.pending_defaults.len();
            let elem = match self.peek_kind() {
                Some(TokenKind::LBracket) | Some(TokenKind::LBrace) => {
                    let nested = self.parse_destruct_pattern()?;
                    DestructElement::Pattern(Box::new(nested))
                }
                Some(TokenKind::Ident) => {
                    let name_tok = self.advance().ok_or("Unexpected EOF")?;
                    let name_span = Span {
                        start: name_tok.span.start,
                        end: name_tok.span.end,
                    };
                    let name = name_tok.literal.clone().ok_or("Expected identifier")?;
                    DestructElement::Ident(name, name_span)
                }
                _ => return Err("Expected identifier or pattern in destructuring".to_string()),
            };
            let elem = self.element_default(elem, mark)?;
            elements.push(Some(elem));

            if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(TokenKind::RBracket)?;
        Ok(DestructPattern::Array(elements))
    }

    fn parse_object_destruct_pattern(&mut self) -> Result<DestructPattern, String> {
        self.expect(TokenKind::LBrace)?;
        let mut props = Vec::new();

        while !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
            // The key may be any IdentifierName (`{ default: d }`, #781) or a string.
            let key_tok = self.advance().ok_or("Expected property name in pattern")?;
            let is_keyword_key = key_tok.kind != TokenKind::Ident;
            if !(Self::is_identifier_name_token(key_tok) || key_tok.kind == TokenKind::String) {
                return Err(format!(
                    "Expected property name in destructuring pattern, got {:?}",
                    key_tok.kind
                ));
            }
            let key_span = Span {
                start: key_tok.span.start,
                end: key_tok.span.end,
            };
            let key = key_tok.literal.clone().ok_or("Expected identifier")?;
            let mark = self.pending_defaults.len();

            let value = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                self.advance();
                // Could be renamed binding or nested pattern
                match self.peek_kind() {
                    Some(TokenKind::LBracket) | Some(TokenKind::LBrace) => {
                        let nested = self.parse_destruct_pattern()?;
                        DestructElement::Pattern(Box::new(nested))
                    }
                    Some(TokenKind::Ident) => {
                        let name_tok = self.advance().ok_or("Unexpected EOF")?;
                        let name_span = Span {
                            start: name_tok.span.start,
                            end: name_tok.span.end,
                        };
                        let name = name_tok.literal.clone().ok_or("Expected identifier")?;
                        DestructElement::Ident(name, name_span)
                    }
                    _ => return Err("Expected identifier or pattern after ':'".to_string()),
                }
            } else {
                // Shorthand: { key } is equivalent to { key: key } (only for a bindable name)
                if is_keyword_key {
                    return Err(format!("`{key}` can't be a binding name; write `{{ {key}: name }}`"));
                }
                DestructElement::Ident(key.clone(), key_span)
            };
            let value = self.element_default(value, mark)?;

            props.push(DestructProp { key, value });

            if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(TokenKind::RBrace)?;
        Ok(DestructPattern::Object(props))
    }

    /// One formal parameter: `name`, `name: T`, `name = expr`, or a destructuring pattern.
    fn parse_fun_param(&mut self) -> Result<FunParam, String> {
        if matches!(
            self.peek_kind(),
            Some(TokenKind::LBracket | TokenKind::LBrace)
        ) {
            let pat_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
            let mark = self.pending_defaults.len();
            let pattern = self.parse_destruct_pattern()?;
            let pat_span = Span { start: pat_start, end: self.previous_span_end() };
            let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                self.advance();
                Some(self.parse_type_annotation()?)
            } else {
                None
            };
            let default = if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
                self.advance();
                Some(self.parse_expr()?)
            } else {
                None
            };
            if let Some(default) = default {
                // `fn f({ a } = {})`: take a plain parameter and destructure `param ?? default` at
                // the top of the body, the same lowering as element defaults (#785), so every
                // backend supports it.
                let after = self.pending_defaults.split_off(mark);
                let temp = self.fresh_temp("p");
                self.pending_defaults.push(PendingDefault {
                    target: DestructElement::Pattern(Box::new(pattern)),
                    temp: Arc::clone(&temp),
                    span: pat_span,
                    default,
                    after,
                });
                return Ok(FunParam::Simple(TypedParam {
                    name: temp,
                    name_span: pat_span,
                    type_ann,
                    default: None,
                }));
            }
            return Ok(FunParam::Destructure {
                pattern,
                type_ann,
                default,
            });
        }
        let param_tok = self.expect_identifier_name()?;
        let name_span = Span {
            start: param_tok.span.start,
            end: param_tok.span.end,
        };
        let param_name = param_tok.literal.clone().ok_or("Expected param name")?;
        let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance();
            Some(self.parse_type_annotation()?)
        } else {
            None
        };
        let default = if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(FunParam::Simple(TypedParam {
            name: param_name,
            name_span,
            type_ann,
            default,
        }))
    }

    /// Parse a generic type-parameter list `<T, U, …>` on a `fn` / `type` declaration, returning the
    /// parameter names. On functions the names are ignored (generic fns run gradually/boxed); on
    /// `type`/`interface` they drive struct monomorphization (`Box<number>` → a native struct).
    fn parse_type_params(&mut self) -> Result<Vec<Arc<str>>, String> {
        let mut params = Vec::new();
        if matches!(self.peek_kind(), Some(TokenKind::Lt)) {
            self.advance(); // <
            while !matches!(self.peek_kind(), Some(TokenKind::Gt)) {
                let tok = self.expect(TokenKind::Ident)?;
                if let Some(n) = &tok.literal {
                    params.push(Arc::from(n.as_ref()));
                }
                if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(TokenKind::Gt)?; // >
        }
        Ok(params)
    }

    /// Specialize a generic struct reference `base<args>` into a concrete synthetic alias name
    /// (e.g. `Box__number`), emitting `type Box__number = { value: number }` once per instantiation
    /// so it lowers to a native struct. Returns `None` if `base` isn't a known generic alias or the
    /// arity mismatches (caller then falls back to erasing the args).
    fn monomorphize_generic(&mut self, base: &str, args: &[TypeAnnotation]) -> Option<String> {
        let (params, body) = self.generic_aliases.get(base)?.clone();
        if params.len() != args.len() {
            return None;
        }
        let spec_name = mangle_generic(base, args);
        if self.generic_done.insert(spec_name.clone()) {
            let subst: HashMap<&str, &TypeAnnotation> =
                params.iter().map(|p| p.as_ref()).zip(args.iter()).collect();
            let concrete = subst_type(&body, &subst);
            let z = Span {
                start: (0, 0),
                end: (0, 0),
            };
            self.generic_specializations.push(Statement::TypeAlias {
                name: Arc::from(spec_name.as_str()),
                name_span: z,
                ty: concrete,
                span: z,
            });
        }
        Some(spec_name)
    }

    /// Parse a generic type-argument list `<T, U, …>` on a type reference (`Array<number>`,
    /// `Map<string, number>`). Nested `Array<Array<T>>` works because tish has no `>>` token.
    fn parse_type_args(&mut self) -> Result<Vec<TypeAnnotation>, String> {
        self.expect(TokenKind::Lt)?; // <
        let mut args = Vec::new();
        if !self.try_close_angle() {
            loop {
                args.push(self.parse_type_annotation()?);
                if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                    self.advance();
                    continue;
                }
                break;
            }
            if !self.try_close_angle() {
                return Err("expected `>` to close type arguments".to_string());
            }
        }
        Ok(args)
    }

    /// Parse a type annotation (number, string, T[], T?, {a: T}, A | B, A & B, Array<T>, etc.)
    fn parse_type_annotation(&mut self) -> Result<TypeAnnotation, String> {
        let base = self.parse_type_intersection()?;

        // Union: T | U | ... (binds looser than `&`)
        if matches!(self.peek_kind(), Some(TokenKind::BitOr)) {
            let mut types = vec![base];
            while matches!(self.peek_kind(), Some(TokenKind::BitOr)) {
                self.advance(); // |
                types.push(self.parse_type_intersection()?);
            }
            return Ok(TypeAnnotation::Union(types));
        }

        Ok(base)
    }

    /// `A & B & …` intersection (binds tighter than `|`).
    fn parse_type_intersection(&mut self) -> Result<TypeAnnotation, String> {
        let base = self.parse_type_postfix()?;
        if matches!(self.peek_kind(), Some(TokenKind::BitAnd)) {
            let mut types = vec![base];
            while matches!(self.peek_kind(), Some(TokenKind::BitAnd)) {
                self.advance(); // &
                types.push(self.parse_type_postfix()?);
            }
            return Ok(TypeAnnotation::Intersection(types));
        }
        Ok(base)
    }

    /// A primary type plus any postfix `[]` (array) and `?` (optional, `T? === T | null`),
    /// chained: `T[]`, `T[][]`, `T?`, `T?[]`, …
    fn parse_type_postfix(&mut self) -> Result<TypeAnnotation, String> {
        let mut t = self.parse_type_primary()?;
        loop {
            match self.peek_kind() {
                Some(TokenKind::LBracket) => {
                    self.advance(); // [
                    self.expect(TokenKind::RBracket)?; // ]
                    t = TypeAnnotation::Array(Box::new(t));
                }
                Some(TokenKind::Question) => {
                    self.advance(); // ?
                    t = TypeAnnotation::Union(vec![
                        t,
                        TypeAnnotation::Simple("null".into(), Span::default()),
                    ]);
                }
                _ => break,
            }
        }
        Ok(t)
    }

    /// Parse a primary type (identifier, object, or function type)
    fn parse_type_primary(&mut self) -> Result<TypeAnnotation, String> {
        match self.peek_kind() {
            Some(TokenKind::Ident) => {
                let tok = self.advance().ok_or("Expected type name")?;
                let name = tok.literal.clone().ok_or("Expected type name")?;
                let span = Span {
                    start: tok.span.start,
                    end: tok.span.end,
                };
                // Generic reference `Name<Args>`: `Array<T>` desugars to the native `T[]`; other
                // generic refs erase their args (the base name resolves to its alias, whose type
                // params already act as unknown -> `Value`).
                if matches!(self.peek_kind(), Some(TokenKind::Lt)) {
                    let args = self.parse_type_args()?;
                    if name.as_ref() == "Array" && args.len() == 1 {
                        return Ok(TypeAnnotation::Array(Box::new(
                            args.into_iter().next().unwrap(),
                        )));
                    }
                    // Monomorphize a generic struct ref `Box<number>` into a synthetic concrete
                    // alias `Box__number` (a native struct). Falls back to erasing the args when
                    // `name` isn't a known generic alias (e.g. forward reference) or arity mismatches.
                    if let Some(spec) = self.monomorphize_generic(name.as_ref(), &args) {
                        return Ok(TypeAnnotation::Simple(Arc::from(spec.as_str()), span));
                    }
                    return Ok(TypeAnnotation::Generic(Box::new(tishlang_ast::GenericRef { name, args, span })));
                }
                Ok(TypeAnnotation::Simple(name, span))
            }
            Some(TokenKind::Type | TokenKind::Declare) => {
                let tok = self.advance().ok_or("Expected type name")?;
                let name = tok.literal.clone().ok_or("Expected type name")?;
                let span = Span {
                    start: tok.span.start,
                    end: tok.span.end,
                };
                Ok(TypeAnnotation::Simple(name, span))
            }
            // Handle keywords that can be type names
            Some(TokenKind::Null) => {
                self.advance();
                Ok(TypeAnnotation::Simple("null".into(), Span::default()))
            }
            Some(TokenKind::Void) => {
                self.advance();
                Ok(TypeAnnotation::Simple("void".into(), Span::default()))
            }
            Some(TokenKind::LBrace) => {
                // Object type: { key: Type, ... }
                self.advance(); // {
                let mut props = Vec::new();
                while !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                    // `for` is a keyword but a common method name (`Symbol.for`); allow it here.
                    let key: Arc<str> = match self.peek_kind() {
                        Some(TokenKind::Ident) => {
                            let tok = self.expect(TokenKind::Ident)?;
                            Arc::from(
                                tok.literal
                                    .as_deref()
                                    .ok_or("Expected property name")?,
                            )
                        }
                        Some(TokenKind::For) => {
                            self.advance();
                            Arc::from("for")
                        }
                        // `type` / `declare` are contextual keywords and ordinary field names
                        // (`{ type: "text" }` in OpenAI messages, DOM events).
                        Some(TokenKind::Type | TokenKind::Declare) => {
                            let tok = self.advance().ok_or("Expected property name")?;
                            Arc::from(tok.literal.as_deref().ok_or("Expected property name")?)
                        }
                        // A quoted key, for names that are keywords or not identifiers
                        // (`"function": { … }`, the shape of an OpenAI tool call).
                        Some(TokenKind::String) => {
                            let tok = self.advance().ok_or("Expected property name")?;
                            Arc::from(tok.literal.as_deref().ok_or("Expected property name")?)
                        }
                        _ => {
                            return Err(format!(
                                "Expected Ident, a string or `for` as object type property name, got {:?}",
                                self.peek_kind()
                            ));
                        }
                    };
                    self.expect(TokenKind::Colon)?;
                    let typ = self.parse_type_annotation()?;
                    props.push((key, typ));
                    if !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                        // Accept `,` or `;` between items (TypeScript-style
                        // semicolons are common in interface/object type
                        // declarations); also tolerate a trailing separator.
                        if matches!(
                            self.peek_kind(),
                            Some(TokenKind::Comma) | Some(TokenKind::Semicolon)
                        ) {
                            self.advance();
                        }
                    }
                }
                self.expect(TokenKind::RBrace)?;
                Ok(TypeAnnotation::Object(props))
            }
            Some(TokenKind::LParen) => {
                // Function type `(T1, T2) => R`, or a grouped type `(T)` — `(A | B)[]`,
                // `((T) => R)?` — when no `=>` follows a single, comma-free element.
                self.advance(); // (
                let mut params = Vec::new();
                let mut comma = false;
                while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                    params.push(self.parse_type_annotation()?);
                    if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                        self.expect(TokenKind::Comma)?;
                        comma = true;
                    }
                }
                self.expect(TokenKind::RParen)?;
                if params.len() == 1 && !comma && !matches!(self.peek_kind(), Some(TokenKind::Arrow)) {
                    return Ok(params.pop().unwrap());
                }
                self.expect(TokenKind::Arrow)?;
                let returns = self.parse_type_annotation()?;
                Ok(TypeAnnotation::Function {
                    params,
                    returns: Box::new(returns),
                })
            }
            // Tuple type: [T1, T2, ...]
            Some(TokenKind::LBracket) => {
                self.advance(); // [
                let mut elems = Vec::new();
                while !matches!(self.peek_kind(), Some(TokenKind::RBracket)) {
                    elems.push(self.parse_type_annotation()?);
                    if !matches!(self.peek_kind(), Some(TokenKind::RBracket)) {
                        self.expect(TokenKind::Comma)?;
                    }
                }
                self.expect(TokenKind::RBracket)?;
                Ok(TypeAnnotation::Tuple(elems))
            }
            // Literal types: "foo", 42, true, false
            Some(TokenKind::String) => {
                let tok = self.advance().ok_or("Expected string literal type")?;
                let s = tok.literal.clone().ok_or("Expected string literal")?;
                Ok(TypeAnnotation::Literal(TypeLiteral::Str(s)))
            }
            Some(TokenKind::Number) => {
                let tok = self.advance().ok_or("Expected number literal type")?;
                let s = tok.literal.as_ref().ok_or("Expected number literal")?;
                let n: f64 = s.parse().map_err(|_| format!("Invalid number: {}", s))?;
                Ok(TypeAnnotation::Literal(TypeLiteral::Num(n)))
            }
            Some(TokenKind::True) => {
                self.advance();
                Ok(TypeAnnotation::Literal(TypeLiteral::Bool(true)))
            }
            Some(TokenKind::False) => {
                self.advance();
                Ok(TypeAnnotation::Literal(TypeLiteral::Bool(false)))
            }
            _ => Err("Expected type annotation".to_string()),
        }
    }

    fn parse_fun_decl(&mut self, async_: bool) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Fn)?.span.start;
        let name_tok = self.expect(TokenKind::Ident)?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected function name")?;
        self.parse_type_params()?; // generic `fn f<T, U>(…)` — fn type params run gradually (boxed)
        self.expect(TokenKind::LParen)?;
        let pmark = self.pending_defaults.len();
        let mut params = Vec::with_capacity(4);
        let mut rest_param = None;
        while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
            if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                self.advance();
                let rest_tok = self.expect(TokenKind::Ident)?;
                let rest_name_span = Span {
                    start: rest_tok.span.start,
                    end: rest_tok.span.end,
                };
                let param_name = rest_tok.literal.clone().ok_or("Expected rest param name")?;
                // Optional type annotation for rest param
                let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                    self.advance();
                    Some(self.parse_type_annotation()?)
                } else {
                    None
                };
                rest_param = Some(TypedParam {
                    name: param_name,
                    name_span: rest_name_span,
                    type_ann,
                    default: None,
                });
                if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                    return Err("Rest parameter must be last".to_string());
                }
                break;
            }
            params.push(self.parse_fun_param()?);
            if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                self.expect(TokenKind::Comma)?;
            }
        }
        self.expect(TokenKind::RParen)?;
        let param_defaults = self.pending_defaults.split_off(pmark);

        // Optional return type: `: Type`
        let return_type = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance();
            Some(self.parse_type_annotation()?)
        } else {
            None
        };

        let body = if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            self.advance(); // =
            let expr = self.parse_expr()?;
            let span = expr.span();
            Box::new(Statement::Block {
                statements: vec![Statement::Return {
                    value: Some(expr),
                    span,
                }],
                span,
            })
        } else {
            Box::new(self.parse_block()?)
        };
        let body = Box::new(Self::prepend_param_defaults(*body, param_defaults));

        // The declaration spans from `fn`/`async` through the END of its body. `parse_block` now
        // ends the body block exactly at its closing `}` (#158), so the body's end IS the function's
        // end. (This previously maxed with `peek().start` — the NEXT token after the function — to
        // compensate for the old block-span truncation, which instead overran the function span past
        // `}` and inflated its folding / document-symbol range onto the following line. #158)
        let end = body.as_ref().span().end;

        Ok(Statement::FunDecl {
            async_,
            name,
            name_span,
            params,
            rest_param,
            return_type,
            body,
            span: Span {
                start: span_start,
                end,
            },
        })
    }

    fn parse_type_alias(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Type)?.span.start;
        let name_tok = self.expect(TokenKind::Ident)?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected type alias name")?;
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::Assign)?;
        let ty = self.parse_type_annotation()?;
        if !type_params.is_empty() {
            self.generic_aliases
                .insert(name.to_string(), (type_params, ty.clone()));
        }
        Ok(Statement::TypeAlias {
            name,
            name_span,
            ty,
            span: self.span_end(span_start),
        })
    }

    /// `interface Name { k: T, ... }` — desugared to `type Name = { ... }` so the checker
    /// (structural matching) and codegen (native `TishStruct_*`) treat it exactly like an
    /// object-type alias. `interface Name extends P1, P2 { ... }` desugars to an intersection
    /// of the parents with the body (see below), so inherited fields participate too.
    fn parse_interface(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Interface)?.span.start;
        let name_tok = self.expect(TokenKind::Ident)?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected interface name")?;
        let type_params = self.parse_type_params()?;

        // `extends Parent1, Parent2` — desugar to an intersection of the parents with the body, so
        // the inherited fields participate in structural checking + native struct emission.
        let mut parents: Vec<TypeAnnotation> = Vec::new();
        if matches!(self.peek_kind(), Some(TokenKind::Ident))
            && self.peek().and_then(|t| t.literal.as_deref()) == Some("extends")
        {
            self.advance(); // extends
            loop {
                parents.push(self.parse_type_postfix()?);
                if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                    self.advance();
                    continue;
                }
                break;
            }
        }

        let body = self.parse_type_annotation()?;
        let ty = if parents.is_empty() {
            body
        } else {
            parents.push(body);
            TypeAnnotation::Intersection(parents)
        };
        if !type_params.is_empty() {
            self.generic_aliases
                .insert(name.to_string(), (type_params, ty.clone()));
        }
        Ok(Statement::TypeAlias {
            name,
            name_span,
            ty,
            span: self.span_end(span_start),
        })
    }

    fn parse_declare(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Declare)?.span.start;
        let async_ = if matches!(self.peek_kind(), Some(TokenKind::Async)) {
            self.advance();
            true
        } else {
            false
        };
        if matches!(self.peek_kind(), Some(TokenKind::Fn)) {
            return self.parse_declare_fun(span_start, async_);
        }
        let const_ = match self.peek_kind() {
            Some(TokenKind::Let) => {
                self.advance();
                false
            }
            Some(TokenKind::Const) => {
                self.advance();
                true
            }
            _ => {
                return Err(
                    "Expected `let`, `const`, `async fn`, or `fn` after `declare`".to_string(),
                );
            }
        };
        let name_tok = self.expect(TokenKind::Ident)?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected identifier")?;
        let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance();
            Some(self.parse_type_annotation()?)
        } else {
            None
        };
        if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            return Err("`declare` cannot have an initializer".to_string());
        }
        Ok(Statement::DeclareVar {
            name,
            name_span,
            type_ann,
            const_,
            span: self.span_end(span_start),
        })
    }

    fn parse_declare_fun(
        &mut self,
        span_start: (usize, usize),
        async_: bool,
    ) -> Result<Statement, String> {
        self.expect(TokenKind::Fn)?;
        let name_tok = self.expect(TokenKind::Ident)?;
        let name_span = Span {
            start: name_tok.span.start,
            end: name_tok.span.end,
        };
        let name = name_tok.literal.clone().ok_or("Expected function name")?;
        self.parse_type_params()?; // generic `fn f<T, U>(…)` — fn type params run gradually (boxed)
        self.expect(TokenKind::LParen)?;
        let pmark = self.pending_defaults.len();
        let mut params = Vec::with_capacity(4);
        let mut rest_param = None;
        while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
            if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                self.advance();
                let rest_tok = self.expect(TokenKind::Ident)?;
                let rest_name_span = Span {
                    start: rest_tok.span.start,
                    end: rest_tok.span.end,
                };
                let param_name = rest_tok.literal.clone().ok_or("Expected rest param name")?;
                let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                    self.advance();
                    Some(self.parse_type_annotation()?)
                } else {
                    None
                };
                rest_param = Some(TypedParam {
                    name: param_name,
                    name_span: rest_name_span,
                    type_ann,
                    default: None,
                });
                if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                    return Err("Rest parameter must be last".to_string());
                }
                break;
            }
            params.push(self.parse_fun_param()?);
            if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                self.expect(TokenKind::Comma)?;
            }
        }
        self.expect(TokenKind::RParen)?;
        self.pending_defaults.truncate(pmark); // a bodiless declaration binds nothing
        let return_type = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance();
            Some(self.parse_type_annotation()?)
        } else {
            None
        };
        if matches!(
            self.peek_kind(),
            Some(TokenKind::Assign | TokenKind::LBrace | TokenKind::Indent)
        ) {
            return Err("`declare function` must not have a body".to_string());
        }
        if matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
            self.advance();
        }
        Ok(Statement::DeclareFun {
            async_,
            name,
            name_span,
            params,
            rest_param,
            return_type,
            span: self.span_end(span_start),
        })
    }

    fn parse_if(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::If)?.span.start;
        self.expect(TokenKind::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(TokenKind::RParen)?;
        let then_branch = Box::new(self.parse_block_or_statement()?);
        let else_branch = if matches!(self.peek_kind(), Some(TokenKind::Else)) {
            self.advance();
            Some(Box::new(self.parse_block_or_statement()?))
        } else {
            None
        };
        Ok(Statement::If {
            cond,
            then_branch,
            else_branch,
            span: self.span_end(span_start),
        })
    }

    fn parse_while(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::While)?.span.start;
        self.expect(TokenKind::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(TokenKind::RParen)?;
        let body = Box::new(self.parse_block_or_statement()?);
        Ok(Statement::While {
            cond,
            body,
            span: self.span_end(span_start),
        })
    }

    fn parse_for(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::For)?.span.start;
        self.expect(TokenKind::LParen)?;
        let init = if matches!(self.peek_kind(), Some(TokenKind::Let | TokenKind::Const)) {
            let mutable = matches!(self.peek_kind(), Some(TokenKind::Let));
            let var_span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
            self.advance();
            // `for (const [k, v] of xs)` / `for (const { a = 1 } of xs)` (#569): iterate a fresh
            // binding and destructure it at the top of each iteration's body.
            if matches!(self.peek_kind(), Some(TokenKind::LBracket | TokenKind::LBrace)) {
                let pat_start = self.peek().map(|t| t.span.start).unwrap_or(var_span_start);
                let mark = self.pending_defaults.len();
                let pattern = self.parse_destruct_pattern()?;
                let recs = self.pending_defaults.split_off(mark);
                let pat_span = Span { start: pat_start, end: self.previous_span_end() };
                let is_of = matches!(self.peek_kind(), Some(TokenKind::Of));
                if !is_of && !matches!(self.peek_kind(), Some(TokenKind::In)) {
                    return Err("Expected `of` or `in` after a destructuring pattern in `for`".to_string());
                }
                self.advance();
                let subject = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                let body = self.parse_block_or_statement()?;
                let temp = self.fresh_temp("it");
                let mut statements = vec![Statement::VarDeclDestructure {
                    pattern,
                    mutable,
                    init: Expr::Ident { name: Arc::clone(&temp), span: pat_span },
                    span: pat_span,
                }];
                Self::default_bindings(recs, mutable, &mut statements);
                let body_span = body.span();
                statements.push(body);
                let body = Box::new(Statement::Block {
                    statements,
                    span: Span { start: pat_span.start, end: body_span.end },
                });
                return Ok(if is_of {
                    Statement::ForOf {
                        name: temp,
                        name_span: pat_span,
                        iterable: subject,
                        body,
                        span: self.span_end(span_start),
                    }
                } else {
                    Statement::ForIn {
                        name: temp,
                        name_span: pat_span,
                        object: subject,
                        body,
                        span: self.span_end(span_start),
                    }
                });
            }
            let for_name_tok = self.expect(TokenKind::Ident)?;
            let name_span = Span {
                start: for_name_tok.span.start,
                end: for_name_tok.span.end,
            };
            let name = for_name_tok.literal.clone().ok_or("Expected identifier")?;
            if matches!(self.peek_kind(), Some(TokenKind::Of)) {
                self.advance();
                let iterable = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                let body = Box::new(self.parse_block_or_statement()?);
                return Ok(Statement::ForOf {
                    name,
                    name_span,
                    iterable,
                    body,
                    span: self.span_end(span_start),
                });
            }
            // `for (let k in obj)` — after a declared loop variable, `in` is for-in enumeration, not
            // the binary `in` operator (#413). Iterates the object's own enumerable keys.
            if matches!(self.peek_kind(), Some(TokenKind::In)) {
                self.advance();
                let object = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                let body = Box::new(self.parse_block_or_statement()?);
                return Ok(Statement::ForIn {
                    name,
                    name_span,
                    object,
                    body,
                    span: self.span_end(span_start),
                });
            }
            let type_ann = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                self.advance();
                Some(self.parse_type_annotation()?)
            } else {
                None
            };
            let init_expr = if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
                self.advance();
                Some(self.parse_expr()?)
            } else {
                None
            };
            let first = Statement::VarDecl {
                name,
                name_span,
                mutable,
                type_ann,
                init: init_expr,
                span: self.span_end(var_span_start),
            };
            // Comma-separated for-init declarators: `for (let i = 0, n = len; ...)`.
            let decl = if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                let mut statements = vec![first];
                while matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                    self.advance();
                    let decl_start = self.peek().map(|t| t.span.start).unwrap_or(var_span_start);
                    statements.push(self.parse_one_declarator(mutable, decl_start)?);
                }
                Statement::Multi {
                    statements,
                    span: self.span_end(var_span_start),
                }
            } else {
                first
            };
            if matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
                self.advance();
            }
            Some(Box::new(decl))
        } else if matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
            None
        } else {
            let st = self.peek().ok_or("Unexpected EOF in for init")?;
            let span_start = st.span.start;
            Some(Box::new(Statement::ExprStmt {
                expr: self.parse_expr()?,
                span: Span {
                    start: span_start,
                    end: self.peek().map(|x| x.span.end).unwrap_or(span_start),
                },
            }))
        };
        if matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
            self.advance();
        }
        let cond = if matches!(
            self.peek_kind(),
            Some(TokenKind::Semicolon | TokenKind::RParen)
        ) {
            None
        } else {
            let c = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            Some(c)
        };
        // `for (init; ; update)` — when the condition is empty we matched `;` above but did not
        // consume it; skip it so `update` / `)` parse correctly (e.g. `for (;;)`).
        if cond.is_none() && matches!(self.peek_kind(), Some(TokenKind::Semicolon)) {
            self.advance();
        }
        let update = if matches!(self.peek_kind(), Some(TokenKind::RParen)) {
            None
        } else {
            let u = self.parse_expr()?;
            Some(u)
        };
        self.expect(TokenKind::RParen)?;
        let body = Box::new(self.parse_block_or_statement()?);
        Ok(Statement::For {
            init,
            cond,
            update,
            body,
            span: self.span_end(span_start),
        })
    }

    fn parse_return(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Return)?.span.start;
        // JS restricted production: `return [no LineTerminator here] Expression`.
        // A line break between `return` and its argument inserts a semicolon, so
        // `return` alone is `return null`. The lexer emits no token for a same-indent
        // line break (only Indent/Dedent on level *changes*), so a braceless
        // `if (c) return` followed by a statement on the next line would otherwise
        // swallow that statement as the return value (#96). Detect the line break by
        // comparing the next token's line to the `return` keyword's line.
        let next_on_new_line = self
            .peek()
            .map(|t| t.span.start.0 > span_start.0)
            .unwrap_or(true);
        let value = if next_on_new_line
            || matches!(
                self.peek_kind(),
                Some(TokenKind::Semicolon | TokenKind::Dedent | TokenKind::RBrace)
            )
            || self.peek_kind().is_none()
        {
            None
        } else {
            Some(self.parse_expr()?)
        };
        Ok(Statement::Return {
            value,
            span: self.span_end(span_start),
        })
    }

    fn parse_switch(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Switch)?.span.start;
        self.expect(TokenKind::LParen)?;
        let expr = self.parse_expr()?;
        self.expect(TokenKind::RParen)?;
        self.expect(TokenKind::LBrace)?;
        // Clauses in source order; `None` is `default` (allowed anywhere, at most once — #783).
        let mut clauses: Vec<(Option<Expr>, Vec<Statement>)> = Vec::new();
        let mut saw_default = false;
        loop {
            let is_case = matches!(self.peek_kind(), Some(TokenKind::Case));
            if is_case || matches!(self.peek_kind(), Some(TokenKind::Default)) {
                self.advance();
                let label = if is_case {
                    Some(self.parse_expr()?)
                } else {
                    if saw_default {
                        return Err("More than one default clause in switch statement".to_string());
                    }
                    saw_default = true;
                    None
                };
                self.expect(TokenKind::Colon)?;
                let mut body = Vec::new();
                while !matches!(
                    self.peek_kind(),
                    Some(TokenKind::Case | TokenKind::Default | TokenKind::RBrace) | None
                ) {
                    body.push(self.parse_statement()?);
                }
                clauses.push((label, body));
            } else if matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                break;
            } else {
                return Err("Expected case or default in switch".to_string());
            }
        }
        self.expect(TokenKind::RBrace)?;
        let default_last = clauses.iter().position(|(l, _)| l.is_none()).map_or(true, |i| i + 1 == clauses.len());
        let falls = clauses.iter().rev().skip(1).any(|(_, b)| !Self::ends_abruptly(b));
        if !default_last || falls {
            self.mark_lowered();
        }
        let (cases, default_body) = Self::lower_switch_fallthrough(clauses);
        Ok(Statement::Switch {
            expr,
            cases,
            default_body,
            span: self.span_end(span_start),
        })
    }

    /// JS fall-through (#782) and `default` in any position (#783), lowered for backends that run
    /// one clause per match. Each clause's body is extended with the following clauses' bodies up
    /// to the first one that ends abruptly (`break`/`continue`/`return`/`throw`); a `break` in the
    /// copied code still leaves the switch, so execution is exactly JS's. The `default` clause moves
    /// to `default_body` (cases are still tried first, in order) with its own fall-through body.
    fn lower_switch_fallthrough(
        clauses: Vec<(Option<Expr>, Vec<Statement>)>,
    ) -> (Vec<(Option<Expr>, Vec<Statement>)>, Option<Vec<Statement>>) {
        let n = clauses.len();
        let mut effective: Vec<Vec<Statement>> = Vec::with_capacity(n);
        for i in 0..n {
            let mut body = clauses[i].1.clone();
            let mut j = i;
            while j + 1 < n && !Self::ends_abruptly(&clauses[j].1) {
                j += 1;
                body.extend(clauses[j].1.iter().cloned());
            }
            effective.push(body);
        }
        let mut cases = Vec::with_capacity(n);
        let mut default_body = None;
        for ((label, _), body) in clauses.into_iter().zip(effective) {
            match label {
                Some(e) => cases.push((Some(e), body)),
                None => default_body = Some(body),
            }
        }
        (cases, default_body)
    }

    /// Whether control never reaches the end of `body` (so a switch clause doesn't fall through).
    fn ends_abruptly(body: &[Statement]) -> bool {
        fn stmt(s: &Statement) -> bool {
            match s {
                Statement::Break { .. }
                | Statement::Continue { .. }
                | Statement::Return { .. }
                | Statement::Throw { .. } => true,
                Statement::Block { statements, .. } | Statement::Multi { statements, .. } => {
                    statements.last().is_some_and(stmt)
                }
                Statement::If { then_branch, else_branch: Some(e), .. } => stmt(then_branch) && stmt(e),
                _ => false,
            }
        }
        body.last().is_some_and(stmt)
    }

    fn parse_do_while(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Do)?.span.start;
        let body = Box::new(self.parse_block_or_statement()?);
        self.expect(TokenKind::While)?;
        self.expect(TokenKind::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(TokenKind::RParen)?;
        Ok(Statement::DoWhile {
            body,
            cond,
            span: self.span_end(span_start),
        })
    }

    fn parse_throw(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Throw)?.span.start;
        let value = self.parse_expr()?;
        Ok(Statement::Throw {
            value,
            span: self.span_end(span_start),
        })
    }

    fn parse_try(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Try)?.span.start;
        let body = Box::new(self.parse_block_or_statement()?);

        let mut catch_param = None;
        let mut catch_param_span = None;
        let mut catch_body = None;
        let mut finally_body = None;

        if matches!(self.peek_kind(), Some(TokenKind::Catch)) {
            self.advance();
            // `catch { … }` binds nothing (ES2019 optional catch binding, #784).
            let mut prelude: Vec<Statement> = Vec::new();
            if matches!(self.peek_kind(), Some(TokenKind::LParen)) {
                self.advance();
                if matches!(self.peek_kind(), Some(TokenKind::LBracket | TokenKind::LBrace)) {
                    // `catch ({ message })`: bind a temporary, destructure it first thing.
                    let pat_start = self.peek().map(|t| t.span.start).unwrap_or(span_start);
                    let mark = self.pending_defaults.len();
                    let pattern = self.parse_destruct_pattern()?;
                    let recs = self.pending_defaults.split_off(mark);
                    let pat_span = Span { start: pat_start, end: self.previous_span_end() };
                    let temp = self.fresh_temp("e");
                    prelude.push(Statement::VarDeclDestructure {
                        pattern,
                        mutable: true,
                        init: Expr::Ident { name: Arc::clone(&temp), span: pat_span },
                        span: pat_span,
                    });
                    Self::default_bindings(recs, true, &mut prelude);
                    catch_param_span = Some(pat_span);
                    catch_param = Some(temp);
                } else {
                    let catch_tok = self.expect(TokenKind::Ident)?;
                    catch_param_span = Some(Span {
                        start: catch_tok.span.start,
                        end: catch_tok.span.end,
                    });
                    catch_param = catch_tok.literal.clone();
                }
                // `catch (e: unknown)` — a type annotation is accepted and erased.
                if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                    self.advance();
                    self.parse_type_annotation()?;
                }
                self.expect(TokenKind::RParen)?;
            }
            let body = self.parse_block_or_statement()?;
            let body = if prelude.is_empty() {
                body
            } else {
                Self::prepend_param_defaults_stmts(body, prelude)
            };
            catch_body = Some(Box::new(body));
        }

        if matches!(self.peek_kind(), Some(TokenKind::Finally)) {
            self.advance();
            finally_body = Some(Box::new(self.parse_block_or_statement()?));
        }

        if catch_body.is_none() && finally_body.is_none() {
            return Err("try statement requires catch or finally".to_string());
        }

        Ok(Statement::Try {
            body,
            catch_param,
            catch_param_span,
            catch_body,
            finally_body,
            span: self.span_end(span_start),
        })
    }

    fn parse_import(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Import)?.span.start;
        let specifiers = if matches!(self.peek_kind(), Some(TokenKind::LBrace)) {
            // Named: import { a, b as c } from "..."
            self.advance();
            let mut specs = Vec::new();
            while !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                let name_tok = self.expect(TokenKind::Ident)?;
                let name_span = Span {
                    start: name_tok.span.start,
                    end: name_tok.span.end,
                };
                let name = name_tok
                    .literal
                    .clone()
                    .ok_or("Expected identifier in import")?;
                // `as` is a dedicated keyword token (also used for casts); in import-specifier
                // position it introduces a rename: `{ foo as bar }`.
                let (alias, alias_span) = if matches!(self.peek_kind(), Some(TokenKind::As)) {
                    self.advance(); // consume 'as'
                    let alias_tok = self.expect(TokenKind::Ident)?;
                    let asp = Span {
                        start: alias_tok.span.start,
                        end: alias_tok.span.end,
                    };
                    (
                        Some(
                            alias_tok
                                .literal
                                .clone()
                                .ok_or("Expected alias after 'as'")?,
                        ),
                        Some(asp),
                    )
                } else {
                    (None, None)
                };
                specs.push(ImportSpecifier::Named {
                    name,
                    name_span,
                    alias,
                    alias_span,
                });
                if !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RBrace)?;
            specs
        } else if matches!(self.peek_kind(), Some(TokenKind::Star)) {
            // Namespace: import * as M from "..."
            self.advance();
            self.expect(TokenKind::As)?;
            let alias_tok = self.expect(TokenKind::Ident)?;
            let name_span = Span {
                start: alias_tok.span.start,
                end: alias_tok.span.end,
            };
            let alias = alias_tok
                .literal
                .clone()
                .ok_or("Expected identifier after 'as'")?;
            vec![ImportSpecifier::Namespace {
                name: alias,
                name_span,
            }]
        } else if matches!(self.peek_kind(), Some(TokenKind::Ident)) {
            // Default: import X from "..."
            let def_tok = self.expect(TokenKind::Ident)?;
            let name_span = Span {
                start: def_tok.span.start,
                end: def_tok.span.end,
            };
            let name = def_tok.literal.clone().ok_or("Expected identifier")?;
            vec![ImportSpecifier::Default { name, name_span }]
        } else {
            return Err("Expected { }, * as name, or default import".to_string());
        };
        let from_tok = self.expect(TokenKind::Ident)?;
        if from_tok.literal.as_deref() != Some("from") {
            return Err("Expected 'from' in import statement".to_string());
        }
        let from = self
            .expect(TokenKind::String)?
            .literal
            .clone()
            .ok_or("Expected string path in import")?;
        Ok(Statement::Import {
            specifiers,
            from,
            span: self.span_end(span_start),
        })
    }

    /// #305 — consume a `from "..."` clause (`from` is a soft keyword: an `Ident` whose spelling is
    /// "from"), returning the module path string.
    fn parse_from_clause(&mut self) -> Result<Arc<str>, String> {
        let from_tok = self.expect(TokenKind::Ident)?;
        if from_tok.literal.as_deref() != Some("from") {
            return Err("Expected 'from' in re-export statement".to_string());
        }
        self.expect(TokenKind::String)?
            .literal
            .clone()
            .ok_or_else(|| "Expected string path in re-export".to_string())
    }

    fn parse_export(&mut self) -> Result<Statement, String> {
        let span_start = self.expect(TokenKind::Export)?.span.start;
        let declaration = if matches!(self.peek_kind(), Some(TokenKind::LBrace)) {
            // #305: re-export named — `export { foo, bar as inc } from "./m"`
            self.advance(); // {
            let mut specifiers = Vec::new();
            while !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                let name_tok = self.expect(TokenKind::Ident)?;
                let name_span = Span {
                    start: name_tok.span.start,
                    end: name_tok.span.end,
                };
                let name = name_tok
                    .literal
                    .clone()
                    .ok_or("Expected identifier in export")?;
                let (alias, alias_span) = if matches!(self.peek_kind(), Some(TokenKind::As)) {
                    self.advance(); // as
                    let alias_tok = self.expect(TokenKind::Ident)?;
                    let asp = Span {
                        start: alias_tok.span.start,
                        end: alias_tok.span.end,
                    };
                    (
                        Some(alias_tok.literal.clone().ok_or("Expected alias after 'as'")?),
                        Some(asp),
                    )
                } else {
                    (None, None)
                };
                specifiers.push(ImportSpecifier::Named {
                    name,
                    name_span,
                    alias,
                    alias_span,
                });
                if !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RBrace)?;
            // #415: the `from` clause is OPTIONAL. `export { a, b as c } from "./m"` re-exports;
            // `export { a, b as c }` (no `from`) is a LOCAL named export of already-declared bindings.
            let from = if matches!(self.peek_kind(), Some(TokenKind::Ident))
                && self.peek().and_then(|t| t.literal.as_deref()) == Some("from")
            {
                Some(self.parse_from_clause()?)
            } else {
                None
            };
            ExportDeclaration::ReExport {
                specifiers,
                all: false,
                from,
                span: self.span_end(span_start),
            }
        } else if matches!(self.peek_kind(), Some(TokenKind::Star)) {
            // #305: re-export all — `export * from "./m"` (always requires `from`).
            self.advance(); // *
            let from = Some(self.parse_from_clause()?);
            ExportDeclaration::ReExport {
                specifiers: Vec::new(),
                all: true,
                from,
                span: self.span_end(span_start),
            }
        } else if matches!(self.peek_kind(), Some(TokenKind::Default)) {
            self.advance();
            let expr = self.parse_expr()?;
            ExportDeclaration::Default(expr)
        } else if matches!(self.peek_kind(), Some(TokenKind::Type)) {
            ExportDeclaration::Named(Box::new(self.parse_type_alias()?))
        } else if matches!(self.peek_kind(), Some(TokenKind::Declare)) {
            ExportDeclaration::Named(Box::new(self.parse_declare()?))
        } else if matches!(self.peek_kind(), Some(TokenKind::Const)) {
            ExportDeclaration::Named(Box::new(self.parse_var_decl(false)?))
        } else if matches!(self.peek_kind(), Some(TokenKind::Let)) {
            ExportDeclaration::Named(Box::new(self.parse_var_decl(true)?))
        } else if matches!(self.peek_kind(), Some(TokenKind::Async))
            || matches!(self.peek_kind(), Some(TokenKind::Fn))
        {
            let async_ = matches!(self.peek_kind(), Some(TokenKind::Async));
            if async_ {
                self.advance();
            }
            ExportDeclaration::Named(Box::new(self.parse_fun_decl(async_)?))
        } else {
            return Err(
                "Expected 'default', 'type', 'declare', 'const', 'let', or 'fn' after export"
                    .to_string(),
            );
        };
        Ok(Statement::Export {
            declaration: Box::new(declaration),
            span: self.span_end(span_start),
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_assign()
    }

    /// #304 — is `e` a side-effect-free l-value whose object/index sub-expressions can be safely
    /// DUPLICATED by a compound/inc-dec desugar (no Call/New/assignment/inc-dec inside)? The desugar
    /// reads and writes the same target, so duplicating a side-effecting sub-expression would run it
    /// twice; those targets keep the existing parse error rather than mis-evaluate.
    fn is_simple_lvalue(e: &Expr) -> bool {
        match e {
            Expr::Ident { .. } | Expr::Literal { .. } => true,
            Expr::Member { object, prop, .. } => {
                Self::is_simple_lvalue(object)
                    && match prop {
                        MemberProp::Name { .. } => true,
                        MemberProp::Expr(pe) => Self::is_simple_lvalue(pe),
                    }
            }
            Expr::Index { object, index, .. } => {
                Self::is_simple_lvalue(object) && Self::is_pure_expr(index)
            }
            _ => false,
        }
    }

    /// Side-effect-free (so the read-modify-write desugar may evaluate it twice): literals, names,
    /// member/index reads and operators over them — `a[i - 1]`, `m[k + "x"]` (#787).
    fn is_pure_expr(e: &Expr) -> bool {
        match e {
            Expr::Ident { .. } | Expr::Literal { .. } => true,
            Expr::Member { object, prop, .. } => {
                Self::is_pure_expr(object)
                    && match prop {
                        MemberProp::Name { .. } => true,
                        MemberProp::Expr(pe) => Self::is_pure_expr(pe),
                    }
            }
            Expr::Index { object, index, .. } => Self::is_pure_expr(object) && Self::is_pure_expr(index),
            Expr::Binary { left, right, .. } | Expr::NullishCoalesce { left, right, .. } => {
                Self::is_pure_expr(left) && Self::is_pure_expr(right)
            }
            Expr::Unary { operand, .. } | Expr::TypeOf { operand, .. } => Self::is_pure_expr(operand),
            Expr::Conditional { cond, then_branch, else_branch, .. } => {
                Self::is_pure_expr(cond) && Self::is_pure_expr(then_branch) && Self::is_pure_expr(else_branch)
            }
            Expr::TemplateLiteral { exprs, .. } => exprs.iter().all(Self::is_pure_expr),
            _ => false,
        }
    }

    /// #304 — does `e` name a member (`obj.x`) or index (`arr[i]`) target the read-modify-write
    /// desugar can handle (a simple l-value)?
    fn is_desugarable_member_target(e: &Expr) -> bool {
        Self::is_simple_lvalue(e)
            && matches!(
                e,
                Expr::Member { prop: MemberProp::Name { .. }, .. } | Expr::Index { .. }
            )
    }

    fn compound_op_to_binop(op: CompoundOp) -> BinOp {
        match op {
            CompoundOp::Add => BinOp::Add,
            CompoundOp::Sub => BinOp::Sub,
            CompoundOp::Mul => BinOp::Mul,
            CompoundOp::Div => BinOp::Div,
            CompoundOp::Mod => BinOp::Mod,
        }
    }

    /// #304 — desugar a read-modify-write on a member/index target into the existing
    /// `MemberAssign`/`IndexAssign` node (so every backend handles it for free). `make_value(read)`
    /// builds the stored value from a clone of the target read (e.g. `read + 1`, `read || rhs`).
    /// Caller must have checked [`Self::is_desugarable_member_target`].
    fn desugar_member_rmw(left: &Expr, span: Span, make_value: impl FnOnce(Expr) -> Expr) -> Expr {
        match left {
            Expr::Member {
                object,
                prop: MemberProp::Name { name, .. },
                ..
            } => Expr::MemberAssign {
                object: object.clone(),
                prop: Arc::clone(name),
                value: Box::new(make_value(left.clone())),
                span,
            },
            Expr::Index { object, index, .. } => Expr::IndexAssign {
                object: object.clone(),
                index: index.clone(),
                value: Box::new(make_value(left.clone())),
                span,
            },
            _ => unreachable!("desugar_member_rmw on non-member/index target"),
        }
    }

    fn parse_assign(&mut self) -> Result<Expr, String> {
        let left = self.parse_conditional()?;

        // Check for simple assignment
        if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
            let start = left.span().start;

            // Variable assignment: x = val
            if let Expr::Ident { name, .. } = &left {
                let name = Arc::clone(name);
                self.advance(); // =
                let value = self.parse_assign()?;
                let end = value.span().end;
                return Ok(Expr::Assign {
                    name,
                    value: Box::new(value),
                    span: Span { start, end },
                });
            }

            // Member assignment: obj.prop = val
            if let Expr::Member {
                object,
                prop: MemberProp::Name {
                    name: prop_name, ..
                },
                ..
            } = &left
            {
                let object = Box::clone(object);
                let prop = Arc::clone(prop_name);
                self.advance(); // =
                let value = self.parse_assign()?;
                let end = value.span().end;
                return Ok(Expr::MemberAssign {
                    object,
                    prop,
                    value: Box::new(value),
                    span: Span { start, end },
                });
            }

            // Index assignment: arr[idx] = val or obj[key] = val
            if let Expr::Index { object, index, .. } = &left {
                let object = Box::clone(object);
                let index = Box::clone(index);
                self.advance(); // =
                let value = self.parse_assign()?;
                let end = value.span().end;
                return Ok(Expr::IndexAssign {
                    object,
                    index,
                    value: Box::new(value),
                    span: Span { start, end },
                });
            }
        }

        // Check for compound assignment (+=, -=, *=, /=, %=)
        let compound_op = match self.peek_kind() {
            Some(TokenKind::PlusAssign) => Some(CompoundOp::Add),
            Some(TokenKind::MinusAssign) => Some(CompoundOp::Sub),
            Some(TokenKind::StarAssign) => Some(CompoundOp::Mul),
            Some(TokenKind::SlashAssign) => Some(CompoundOp::Div),
            Some(TokenKind::PercentAssign) => Some(CompoundOp::Mod),
            _ => None,
        };

        if let Some(op) = compound_op {
            let is_ident = matches!(&left, Expr::Ident { .. });
            if is_ident || Self::is_desugarable_member_target(&left) {
                let start = left.span().start;
                self.advance(); // consume the compound operator
                let value = self.parse_assign()?;
                let end = value.span().end;
                let span = Span { start, end };
                if let Expr::Ident { name, .. } = &left {
                    return Ok(Expr::CompoundAssign {
                        name: Arc::clone(name),
                        op,
                        value: Box::new(value),
                        span,
                    });
                }
                // #304: `obj.x += e` / `arr[i] *= e` -> MemberAssign/IndexAssign(read <op> e).
                let binop = Self::compound_op_to_binop(op);
                return Ok(Self::desugar_member_rmw(&left, span, move |read| Expr::Binary {
                    left: Box::new(read),
                    op: binop,
                    right: Box::new(value),
                    span,
                }));
            }
        }

        // Check for logical assignment (&&=, ||=, ??=)
        let logical_op = match self.peek_kind() {
            Some(TokenKind::AndAndAssign) => Some(LogicalAssignOp::AndAnd),
            Some(TokenKind::OrOrAssign) => Some(LogicalAssignOp::OrOr),
            Some(TokenKind::NullishAssign) => Some(LogicalAssignOp::Nullish),
            _ => None,
        };

        if let Some(op) = logical_op {
            let is_ident = matches!(&left, Expr::Ident { .. });
            if is_ident || Self::is_desugarable_member_target(&left) {
                let start = left.span().start;
                self.advance(); // consume the logical assign operator
                let value = self.parse_assign()?;
                let end = value.span().end;
                let span = Span { start, end };
                if let Expr::Ident { name, .. } = &left {
                    return Ok(Expr::LogicalAssign {
                        name: Arc::clone(name),
                        op,
                        value: Box::new(value),
                        span,
                    });
                }
                // #304: `obj.x ||= e` -> MemberAssign/IndexAssign(read || e) (short-circuit preserved,
                // since `||`/`&&`/`??` evaluate the RHS lazily).
                return Ok(Self::desugar_member_rmw(&left, span, move |read| match op {
                    LogicalAssignOp::OrOr => Expr::Binary {
                        left: Box::new(read),
                        op: BinOp::Or,
                        right: Box::new(value),
                        span,
                    },
                    LogicalAssignOp::AndAnd => Expr::Binary {
                        left: Box::new(read),
                        op: BinOp::And,
                        right: Box::new(value),
                        span,
                    },
                    LogicalAssignOp::Nullish => Expr::NullishCoalesce {
                        left: Box::new(read),
                        right: Box::new(value),
                        span,
                    },
                }));
            }
        }

        Ok(left)
    }

    fn parse_conditional(&mut self) -> Result<Expr, String> {
        let cond = self.parse_nullish_coalesce()?;
        if matches!(self.peek_kind(), Some(TokenKind::Question)) {
            let start = cond.span().start;
            self.advance(); // ?
            let then_branch = self.parse_expr()?;
            self.expect(TokenKind::Colon)?;
            let else_branch = self.parse_conditional()?; // right-associative
            let end = else_branch.span().end;
            Ok(Expr::Conditional {
                cond: Box::new(cond),
                then_branch: Box::new(then_branch),
                else_branch: Box::new(else_branch),
                span: Span { start, end },
            })
        } else {
            Ok(cond)
        }
    }

    fn parse_nullish_coalesce(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_or()?;
        while matches!(self.peek_kind(), Some(TokenKind::NullishCoalesce)) {
            self.advance();
            let right = self.parse_or()?;
            let start = left.span().start;
            let end = right.span().end;
            left = Expr::NullishCoalesce {
                left: Box::new(left),
                right: Box::new(right),
                span: Span { start, end },
            };
        }
        Ok(left)
    }

    // Binary operators generated by macros to reduce duplication
    binary_single_op!(parse_or, parse_and, Or, BinOp::Or);
    binary_single_op!(parse_and, parse_bit_or, And, BinOp::And);
    binary_single_op!(parse_bit_or, parse_bit_xor, BitOr, BinOp::BitOr);
    binary_single_op!(parse_bit_xor, parse_bit_and, BitXor, BinOp::BitXor);
    binary_single_op!(parse_bit_and, parse_shift, BitAnd, BinOp::BitAnd);

    binary_multi_op!(parse_shift, parse_equality, Shl => BinOp::Shl, Shr => BinOp::Shr, UShr => BinOp::UShr);

    // Loose equality `==` / `!=` is rejected at parse, uniformly across every backend (#244). Its
    // coercion is a footgun, and leaving it accepted was a portability trap: interp/vm silently
    // treated `==` as strict, the `--target js` backend emitted true JS loose `==` (so `1 == "1"`
    // disagreed), and the native-rust backend refused to compile it. Only `===` / `!==` are accepted;
    // `Eq` / `Ne` produce an actionable error pointing at the strict form. `StrictEq` / `StrictNe`
    // parse exactly as the generic `binary_multi_op!` would.
    fn parse_equality(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_comparison()?;
        loop {
            let op = match self.peek_kind() {
                Some(TokenKind::StrictEq) => BinOp::StrictEq,
                Some(TokenKind::StrictNe) => BinOp::StrictNe,
                Some(TokenKind::Eq) => {
                    let at = self
                        .peek()
                        .map(|t| format!("{:?}", t.span))
                        .unwrap_or_else(|| "EOF".to_string());
                    return Err(format!(
                        "Loose equality '==' is not supported — use strict '===' (at {})",
                        at
                    ));
                }
                Some(TokenKind::Ne) => {
                    let at = self
                        .peek()
                        .map(|t| format!("{:?}", t.span))
                        .unwrap_or_else(|| "EOF".to_string());
                    return Err(format!(
                        "Loose inequality '!=' is not supported — use strict '!==' (at {})",
                        at
                    ));
                }
                _ => break,
            };
            self.advance();
            let right = self.parse_comparison()?;
            let start = expr_span(&left).start;
            let end = expr_span(&right).end;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
                span: Span { start, end },
            };
        }
        Ok(left)
    }
    binary_multi_op!(parse_comparison, parse_term,
        Lt => BinOp::Lt, Le => BinOp::Le, Gt => BinOp::Gt, Ge => BinOp::Ge, In => BinOp::In);
    binary_multi_op!(parse_term, parse_factor, Plus => BinOp::Add, Minus => BinOp::Sub);
    binary_multi_op!(parse_factor, parse_pow, Star => BinOp::Mul, Slash => BinOp::Div, Percent => BinOp::Mod);

    fn parse_pow(&mut self) -> Result<Expr, String> {
        let left = self.parse_unary()?;
        if matches!(self.peek_kind(), Some(TokenKind::StarStar)) {
            self.advance();
            let right = self.parse_pow()?; // right-associative
            let start = left.span().start;
            let end = right.span().end;
            return Ok(Expr::Binary {
                left: Box::new(left),
                op: BinOp::Pow,
                right: Box::new(right),
                span: Span { start, end },
            });
        }
        Ok(left)
    }

    /// Depth-guarded wrapper (#381): every expression operand and every nested `(…)`/`[…]`/`{…}`/
    /// prefix-op re-enters `parse_unary`, so bounding it here bounds all expression nesting. The
    /// `-= 1` runs on both the `Ok` and `Err` paths, keeping the counter balanced.
    fn parse_unary(&mut self) -> Result<Expr, String> {
        self.enter_depth()?;
        // Grow the stack on demand (each nesting level costs a whole precedence-chain of frames), so
        // we reach the MAX_PARSE_DEPTH bound and return a catchable error rather than overflowing.
        let r = stacker::maybe_grow(STACK_RED_ZONE, STACK_GROW, || self.parse_unary_inner());
        self.depth -= 1;
        r
    }

    fn parse_unary_inner(&mut self) -> Result<Expr, String> {
        // Handle prefix ++/-- (consolidated)
        if let Some(is_inc) = match self.peek_kind() {
            Some(TokenKind::PlusPlus) => Some(true),
            Some(TokenKind::MinusMinus) => Some(false),
            _ => None,
        } {
            let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
            self.advance();
            let operand = self.parse_unary()?;
            if let Expr::Ident { name, span } = &operand {
                let name = Arc::clone(name);
                let span = Span {
                    start: span_start,
                    end: span.end,
                };
                return Ok(if is_inc {
                    Expr::PrefixInc { name, span }
                } else {
                    Expr::PrefixDec { name, span }
                });
            }
            // #304: prefix `++obj.x` / `--arr[i]` on a member/index target. Desugars to a
            // read-modify-write, which yields the NEW value — exactly prefix semantics.
            if Self::is_desugarable_member_target(&operand) {
                self.mark_lowered();
                let span = Span {
                    start: span_start,
                    end: operand.span().end,
                };
                let binop = if is_inc { BinOp::Add } else { BinOp::Sub };
                return Ok(Self::desugar_member_rmw(&operand, span, |read| Expr::Binary {
                    left: Box::new(read),
                    op: binop,
                    right: Box::new(Expr::Literal {
                        value: Literal::Number(1.0),
                        span,
                    }),
                    span,
                }));
            }
            return Err(format!(
                "Prefix {} requires an identifier",
                if is_inc { "++" } else { "--" }
            ));
        }
        let op = match self.peek_kind() {
            Some(TokenKind::Not) => UnaryOp::Not,
            Some(TokenKind::Minus) => UnaryOp::Neg,
            Some(TokenKind::Plus) => UnaryOp::Pos,
            Some(TokenKind::BitNot) => UnaryOp::BitNot,
            Some(TokenKind::Void) => UnaryOp::Void,
            Some(TokenKind::TypeOf) => {
                let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
                self.advance();
                let operand = self.parse_unary()?;
                let end = operand.span().end;
                return Ok(Expr::TypeOf {
                    operand: Box::new(operand),
                    span: Span {
                        start: span_start,
                        end,
                    },
                });
            }
            Some(TokenKind::Delete) => {
                let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
                self.advance();
                let target = self.parse_unary()?;
                let end = target.span().end;
                return Ok(Expr::Delete {
                    target: Box::new(target),
                    span: Span {
                        start: span_start,
                        end,
                    },
                });
            }
            Some(TokenKind::Await) => {
                let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
                self.advance();
                let operand = self.parse_unary()?;
                let end = operand.span().end;
                return Ok(Expr::Await {
                    operand: Box::new(operand),
                    span: Span {
                        start: span_start,
                        end,
                    },
                });
            }
            _ => return self.parse_postfix(),
        };
        let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
        self.advance();
        let operand = self.parse_unary()?;
        let end = operand.span().end;
        Ok(Expr::Unary {
            op,
            operand: Box::new(operand),
            span: Span {
                start: span_start,
                end,
            },
        })
    }

    /// Member chain (`.`, `?.`, `[]`) without consuming a call `(...)`.
    fn parse_member_expression_no_call(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        while let Some(kind) = self.peek_kind() {
            match kind {
                TokenKind::Dot | TokenKind::OptionalChain => {
                    let optional = kind == TokenKind::OptionalChain;
                    self.advance();
                    let prop_tok = self.expect_ident_or_type_member_name()?;
                    let prop = prop_tok.literal.clone().ok_or("Expected property name")?;
                    let prop_span = Span {
                        start: prop_tok.span.start,
                        end: prop_tok.span.end,
                    };
                    let start = expr.span().start;
                    let end = self.peek().map(|x| x.span.start).unwrap_or(start);
                    expr = Expr::Member {
                        object: Box::new(expr),
                        prop: MemberProp::Name {
                            name: prop,
                            span: prop_span,
                        },
                        optional,
                        span: Span { start, end },
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let index = self.parse_expr()?;
                    self.expect(TokenKind::RBracket)?;
                    let start = expr.span().start;
                    let end = self.peek().map(|x| x.span.start).unwrap_or(start);
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                        optional: false,
                        span: Span { start, end },
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    /// ECMAScript `NewExpression`: `new` chains, then member expression without call, optional `(...)`.
    fn parse_new_expression(&mut self) -> Result<Expr, String> {
        if matches!(self.peek_kind(), Some(TokenKind::New)) {
            let span_start = self.peek().map(|t| t.span.start).unwrap_or((0, 0));
            self.advance();
            let callee = Box::new(self.parse_new_expression()?);
            let args = if matches!(self.peek_kind(), Some(TokenKind::LParen)) {
                self.advance();
                let mut args = Vec::new();
                while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                    if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                        self.advance();
                        let arg_expr = self.parse_expr()?;
                        args.push(CallArg::Spread(arg_expr));
                    } else {
                        let arg_expr = self.parse_expr()?;
                        args.push(CallArg::Expr(arg_expr));
                    }
                    if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                        self.expect(TokenKind::Comma)?;
                    }
                }
                self.expect(TokenKind::RParen)?;
                args
            } else {
                Vec::new()
            };
            let end = self
                .peek()
                .map(|x| x.span.start)
                .unwrap_or(callee.as_ref().span().end);
            Ok(Expr::New {
                callee,
                args,
                span: Span {
                    start: span_start,
                    end,
                },
            })
        } else {
            self.parse_member_expression_no_call()
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let expr = if matches!(self.peek_kind(), Some(TokenKind::New)) {
            self.parse_new_expression()?
        } else {
            self.parse_primary()?
        };
        self.parse_postfix_links(expr)
    }

    /// `base?.rest` short-circuits the WHOLE chain (#788): when `base` is null the result is null
    /// and nothing after `?.` runs — `n?.f()`, `n?.a.b`, `n?.[k]()`. Lowered to
    /// `base === null ? null : base.rest`; a base with side effects is bound once via an inline
    /// arrow (`((t) => t === null ? null : t.rest)(base)`) so it is evaluated exactly once.
    fn parse_optional_chain(&mut self, base: Expr) -> Result<Expr, String> {
        self.mark_lowered();
        let span = base.span();
        let (head, temp) = if Self::is_pure_expr(&base) {
            (base.clone(), None)
        } else {
            let t = self.fresh_temp("oc");
            (Expr::Ident { name: Arc::clone(&t), span }, Some(t))
        };
        // The first link, applied to the head without `?.`.
        let first = match self.peek_kind() {
            Some(TokenKind::LBracket) => {
                self.advance();
                let index = self.parse_expr()?;
                self.expect(TokenKind::RBracket)?;
                Expr::Index {
                    object: Box::new(head.clone()),
                    index: Box::new(index),
                    optional: false,
                    span: Span { start: span.start, end: self.previous_span_end() },
                }
            }
            Some(TokenKind::LParen) => {
                // `f?.(args)`: re-enter the link loop with the call as the first link.
                head.clone()
            }
            _ => {
                let prop_tok = self.expect_ident_or_type_member_name()?;
                let prop = prop_tok.literal.clone().ok_or("Expected property name")?;
                let prop_span = Span { start: prop_tok.span.start, end: prop_tok.span.end };
                Expr::Member {
                    object: Box::new(head.clone()),
                    prop: MemberProp::Name { name: prop, span: prop_span },
                    optional: false,
                    span: Span { start: span.start, end: self.previous_span_end() },
                }
            }
        };
        let chain = self.parse_postfix_links(first)?;
        let end = self.previous_span_end();
        let whole = Span { start: span.start, end };
        let null_lit = Expr::Literal { value: Literal::Null, span: whole };
        let guard = |subject: Expr, chain: Expr| Expr::Conditional {
            cond: Box::new(Expr::Binary {
                left: Box::new(subject),
                op: BinOp::StrictEq,
                right: Box::new(null_lit.clone()),
                span: whole,
            }),
            then_branch: Box::new(null_lit.clone()),
            else_branch: Box::new(chain),
            span: whole,
        };
        Ok(match temp {
            None => guard(head, chain),
            Some(t) => Expr::Call {
                callee: Box::new(Expr::ArrowFunction {
                    async_: false,
                    params: vec![FunParam::Simple(TypedParam {
                        name: Arc::clone(&t),
                        name_span: span,
                        type_ann: None,
                        default: None,
                    })],
                    body: ArrowBody::Expr(Box::new(guard(
                        Expr::Ident { name: Arc::clone(&t), span },
                        chain,
                    ))),
                    span: whole,
                }),
                args: vec![CallArg::Expr(base)],
                span: whole,
            },
        })
    }

    /// The member / index / call / postfix links after a primary expression.
    fn parse_postfix_links(&mut self, mut expr: Expr) -> Result<Expr, String> {
        while let Some(kind) = self.peek_kind() {
            match kind {
                TokenKind::OptionalChain => {
                    self.advance();
                    return self.parse_optional_chain(expr);
                }
                // `expr as Type` — a type assertion. Gradual + erased: consume the type and keep the
                // expression unchanged (no runtime effect; the checker is already lenient on what it
                // can't prove, so the assertion's only job — silencing a strict error — is moot).
                TokenKind::As => {
                    self.advance(); // as
                    self.parse_type_annotation()?;
                }
                TokenKind::LParen => {
                    self.advance();
                    let mut args = Vec::new();
                    while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                        if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                            self.advance();
                            let arg_expr = self.parse_expr()?;
                            args.push(CallArg::Spread(arg_expr));
                        } else {
                            let arg_expr = self.parse_expr()?;
                            args.push(CallArg::Expr(arg_expr));
                        }
                        if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                            self.expect(TokenKind::Comma)?;
                        }
                    }
                    self.expect(TokenKind::RParen)?;
                    let start = expr.span().start;
                    let end = self.peek().map(|x| x.span.start).unwrap_or(start);
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        span: Span { start, end },
                    };
                }
                TokenKind::Dot => {
                    let optional = false;
                    self.advance();
                    let prop_tok = self.expect_ident_or_type_member_name()?;
                    let prop = prop_tok.literal.clone().ok_or("Expected property name")?;
                    let prop_span = Span {
                        start: prop_tok.span.start,
                        end: prop_tok.span.end,
                    };
                    let start = expr.span().start;
                    let end = self.peek().map(|x| x.span.start).unwrap_or(start);
                    expr = Expr::Member {
                        object: Box::new(expr),
                        prop: MemberProp::Name {
                            name: prop,
                            span: prop_span,
                        },
                        optional,
                        span: Span { start, end },
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let index = self.parse_expr()?;
                    self.expect(TokenKind::RBracket)?;
                    let start = expr.span().start;
                    let end = self.peek().map(|x| x.span.start).unwrap_or(start);
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                        optional: false,
                        span: Span { start, end },
                    };
                }
                // `[no LineTerminator here]` before postfix `++`/`--`: on a new line it is the
                // prefix operator of the next statement (`++i⏎--i`), as in JavaScript (#787).
                TokenKind::PlusPlus | TokenKind::MinusMinus if self.starts_line(self.pos) => break,
                TokenKind::PlusPlus | TokenKind::MinusMinus => {
                    let is_inc = kind == TokenKind::PlusPlus;
                    if let Expr::Ident {
                        name,
                        span: ident_span,
                    } = &expr
                    {
                        let name = Arc::clone(name);
                        let tok = self.advance().ok_or("Unexpected EOF")?;
                        let span = Span {
                            start: ident_span.start,
                            end: tok.span.end,
                        };
                        expr = if is_inc {
                            Expr::PostfixInc { name, span }
                        } else {
                            Expr::PostfixDec { name, span }
                        };
                    } else if Self::is_desugarable_member_target(&expr) {
                        // #304: postfix `obj.x++` / `arr[i]--` on a member/index target. Desugars to a
                        // read-modify-write (statement-position semantics: yields the NEW value; the
                        // old-value result in expression position is a documented follow-up).
                        let start = expr.span().start;
                        let tok = self.advance().ok_or("Unexpected EOF")?;
                        let span = Span {
                            start,
                            end: tok.span.end,
                        };
                        let binop = if is_inc { BinOp::Add } else { BinOp::Sub };
                        expr = Self::desugar_member_rmw(&expr, span, |read| Expr::Binary {
                            left: Box::new(read),
                            op: binop,
                            right: Box::new(Expr::Literal {
                                value: Literal::Number(1.0),
                                span,
                            }),
                            span,
                        });
                    } else {
                        break;
                    }
                }
                TokenKind::Question => {
                    // Ternary is parsed in parse_conditional for correct precedence
                    break;
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let t = self.advance().ok_or("Unexpected EOF")?;
        let span = Span {
            start: t.span.start,
            end: t.span.end,
        };
        match t.kind {
            TokenKind::Number => {
                let s = t.literal.as_ref().ok_or("Expected number")?;
                let n: f64 = s.parse().map_err(|_| format!("Invalid number: {}", s))?;
                Ok(Expr::Literal {
                    value: Literal::Number(n),
                    span,
                })
            }
            TokenKind::String => {
                let s = t.literal.clone().ok_or("Expected string")?;
                Ok(Expr::Literal {
                    value: Literal::String(s),
                    span,
                })
            }
            TokenKind::Regex => {
                // #299: `/pattern/flags` desugars to `new RegExp("pattern", "flags")`. Every backend
                // already lowers `new RegExp(str, str)`, so no codegen change is needed. The lexer
                // encodes the literal as `pattern\0flags`; the pattern is kept verbatim (e.g. `\d+`).
                let lit = t.literal.clone().ok_or("Expected regex literal")?;
                let (pat, flags) = match lit.split_once('\u{0}') {
                    Some((p, f)) => (Arc::from(p), Arc::from(f)),
                    None => (Arc::clone(&lit), Arc::from("")),
                };
                Ok(Expr::New {
                    callee: Box::new(Expr::Ident {
                        name: Arc::from("RegExp"),
                        span,
                    }),
                    args: vec![
                        CallArg::Expr(Expr::Literal {
                            value: Literal::String(pat),
                            span,
                        }),
                        CallArg::Expr(Expr::Literal {
                            value: Literal::String(flags),
                            span,
                        }),
                    ],
                    span,
                })
            }
            TokenKind::True => Ok(Expr::Literal {
                value: Literal::Bool(true),
                span,
            }),
            TokenKind::False => Ok(Expr::Literal {
                value: Literal::Bool(false),
                span,
            }),
            TokenKind::Null => Ok(Expr::Literal {
                value: Literal::Null,
                span,
            }),
            // `async` in expression position (#428): an async arrow — `async () => …` /
            // `async x => …` — or an async function EXPRESSION — `async function (…) {…}` /
            // named `async function f(…) {…}` (desugars to an async ArrowFunction exactly like
            // the non-async `function` expression form, #464). The body runs in async context
            // (`await` allowed).
            TokenKind::Async => {
                if matches!(self.peek_kind(), Some(TokenKind::LParen)) {
                    self.advance(); // consume `(`
                    if let Some(arrow) = self.try_parse_arrow_function(&span, true)? {
                        return Ok(arrow);
                    }
                    return Err("Expected an arrow function after `async (`".to_string());
                }
                // `async function (…) {…}` / `async function f(…) {…}`: `function` (`Fn`)
                // followed by `(` or an identifier is a function expression, mirroring the
                // non-async arm below. Checked BEFORE the single-param-arrow branch, which
                // would otherwise consume `function` as a parameter name and demand `=>`.
                if matches!(self.peek_kind(), Some(TokenKind::Fn))
                    && matches!(
                        self.peek_ahead_kind(1),
                        Some(TokenKind::LParen | TokenKind::Ident)
                    )
                {
                    self.advance(); // consume `function`
                    return self.parse_function_expr_tail(&span, true);
                }
                if matches!(
                    self.peek_kind(),
                    Some(TokenKind::Ident | TokenKind::Fn | TokenKind::Type)
                ) {
                    let name_tok = self.advance().ok_or("Expected parameter name")?;
                    let name = name_tok.literal.clone().ok_or("Expected parameter name")?;
                    let name_span = Span {
                        start: name_tok.span.start,
                        end: name_tok.span.end,
                    };
                    self.expect(TokenKind::Arrow)?;
                    let body = self.parse_arrow_body()?;
                    let end = self.previous_span_end();
                    return Ok(Expr::ArrowFunction {
                        async_: true,
                        params: vec![FunParam::Simple(TypedParam {
                            name,
                            name_span,
                            type_ann: None,
                            default: None,
                        })],
                        body,
                        span: Span {
                            start: span.start,
                            end,
                        },
                    });
                }
                Err(
                    "`async` in expression position must be followed by an arrow function (`async () => …`)"
                        .to_string(),
                )
            }
            // `fn` / `type` as a value reference or single-param arrow head (issue #55), OR a function
            // EXPRESSION `function (…) {…}` / named `function f(…) {…}` (#464). statement-leading
            // `function`/`type` decls are handled in parse_statement.
            TokenKind::Ident | TokenKind::Fn | TokenKind::Type => {
                let name = t.literal.clone().ok_or("Expected ident")?;
                let is_fn_kw = t.kind == TokenKind::Fn;
                // Function expression: `function` (`Fn`) followed by `(` (anonymous) or an identifier
                // (named) has no other valid meaning in value position. `t` is no longer read past
                // here, so borrowing `self` for the peek is sound.
                if is_fn_kw
                    && matches!(self.peek_kind(), Some(TokenKind::LParen | TokenKind::Ident))
                {
                    return self.parse_function_expr_tail(&span, false);
                }
                // Check if this is a single-param arrow function: x => ...
                if matches!(self.peek_kind(), Some(TokenKind::Arrow)) {
                    self.advance(); // consume =>
                    let body = self.parse_arrow_body()?;
                    let end = self.previous_span_end();
                    return Ok(Expr::ArrowFunction {
                        async_: false,
                        params: vec![FunParam::Simple(TypedParam {
                            name: name.clone(),
                            name_span: span,
                            type_ann: None,
                            default: None,
                        })],
                        body,
                        span: Span {
                            start: span.start,
                            end,
                        },
                    });
                }
                Ok(Expr::Ident { name, span })
            }
            TokenKind::LParen => {
                // Check if this is an arrow function: (params) => ...
                if let Some(arrow_fn) = self.try_parse_arrow_function(&span, false)? {
                    return Ok(arrow_fn);
                }
                // Otherwise it's a grouping expression
                let expr = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::LBracket => {
                let mut elements = Vec::new();
                while !matches!(self.peek_kind(), Some(TokenKind::RBracket)) {
                    if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                        self.advance();
                        let expr = self.parse_expr()?;
                        elements.push(ArrayElement::Spread(expr));
                    } else {
                        let expr = self.parse_expr()?;
                        elements.push(ArrayElement::Expr(expr));
                    }
                    if !matches!(self.peek_kind(), Some(TokenKind::RBracket)) {
                        self.expect(TokenKind::Comma)?;
                    }
                }
                self.expect(TokenKind::RBracket)?;
                Ok(Expr::Array {
                    elements,
                    span: Span {
                        start: span.start,
                        end: self.peek().map(|x| x.span.end).unwrap_or(span.end),
                    },
                })
            }
            TokenKind::Lt => {
                // JSX: <Tag or <>
                match self.peek_kind() {
                    Some(TokenKind::Ident) => self.parse_jsx_element(span.start),
                    Some(TokenKind::Gt) => self.parse_jsx_fragment(span.start),
                    _ => Err(format!(
                        "Invalid JSX: expected tag name or <> after <, got {:?}",
                        self.peek_kind()
                    )),
                }
            }
            TokenKind::LBrace => {
                let mut props = Vec::new();
                while !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                    if matches!(self.peek_kind(), Some(TokenKind::Spread)) {
                        self.advance();
                        let expr = self.parse_expr()?;
                        props.push(ObjectProp::Spread(expr));
                    } else if matches!(self.peek_kind(), Some(TokenKind::LBracket)) {
                        // Computed key `{ [expr]: v }` (#786). Lowered to an in-order spread of
                        // `Object.fromEntries([[expr, v]])`, so every backend handles it with the
                        // existing spread path: keys and values evaluate left to right, later keys
                        // win, and the key goes through ToPropertyKey (String) like JS.
                        self.mark_lowered();
                        let kstart = self.advance().map(|t| t.span.start).unwrap_or(span.start);
                        let key_expr = self.parse_expr()?;
                        self.expect(TokenKind::RBracket)?;
                        self.expect(TokenKind::Colon)?;
                        let value = self.parse_expr()?;
                        let sp = Span { start: kstart, end: value.span().end };
                        let entry = Expr::Array {
                            elements: vec![ArrayElement::Expr(key_expr), ArrayElement::Expr(value)],
                            span: sp,
                        };
                        let call = Expr::Call {
                            callee: Box::new(Expr::Member {
                                object: Box::new(Expr::Ident { name: Arc::from("Object"), span: sp }),
                                prop: MemberProp::Name { name: Arc::from("fromEntries"), span: sp },
                                optional: false,
                                span: sp,
                            }),
                            args: vec![CallArg::Expr(Expr::Array {
                                elements: vec![ArrayElement::Expr(entry)],
                                span: sp,
                            })],
                            span: sp,
                        };
                        props.push(ObjectProp::Spread(call));
                    } else {
                        if matches!(self.peek_kind(), Some(TokenKind::Number)) {
                            self.mark_lowered();
                        }
                        let key_tok = self.advance().ok_or("Expected object key")?;
                        let (key, key_span, is_ident_key) = match key_tok.kind {
                            TokenKind::Ident | TokenKind::Type | TokenKind::Declare => {
                                let k = key_tok.literal.clone().ok_or("Expected key")?;
                                let sp = Span {
                                    start: key_tok.span.start,
                                    end: key_tok.span.end,
                                };
                                (k, sp, true)
                            }
                            // Numeric key `{ 2: v }` → its canonical string `"2"` (`1.50` → `"1.5"`, #786).
                            TokenKind::Number => {
                                let raw = key_tok.literal.clone().ok_or("Expected number key")?;
                                let n: f64 = raw.parse().map_err(|_| format!("Invalid number key: {raw}"))?;
                                let sp = Span {
                                    start: key_tok.span.start,
                                    end: key_tok.span.end,
                                };
                                (Arc::from(Self::number_key(n).as_str()), sp, false)
                            }
                            // Reserved words are valid keys: `{ default: 1, new: 2 }` (#781).
                            _ if Self::is_identifier_name_token(key_tok) => {
                                let k = key_tok.literal.clone().ok_or("Expected key")?;
                                let sp = Span {
                                    start: key_tok.span.start,
                                    end: key_tok.span.end,
                                };
                                (k, sp, false)
                            }
                            TokenKind::String => {
                                let k = key_tok.literal.clone().ok_or("Expected string key")?;
                                let sp = Span {
                                    start: key_tok.span.start,
                                    end: key_tok.span.end,
                                };
                                (k, sp, false)
                            }
                            _ => {
                                return Err(format!(
                                    "Expected object key (ident or string), got {:?}",
                                    key_tok.kind
                                ))
                            }
                        };
                        let value = if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
                            self.expect(TokenKind::Colon)?;
                            self.parse_expr()?
                        } else {
                            // ES6 shorthand: { key } => { key: key } (ident only, not string keys)
                            if is_ident_key {
                                Expr::Ident {
                                    name: key.clone(),
                                    span: key_span,
                                }
                            } else {
                                return Err(format!("Key `{key}` in object literal requires an explicit value (key: value)"));
                            }
                        };
                        props.push(ObjectProp::KeyValue(key, value, key_span));
                    }
                    if !matches!(self.peek_kind(), Some(TokenKind::RBrace)) {
                        self.expect(TokenKind::Comma)?;
                    }
                }
                self.expect(TokenKind::RBrace)?;
                Ok(Expr::Object {
                    props,
                    span: Span {
                        start: span.start,
                        end: self.peek().map(|x| x.span.end).unwrap_or(span.end),
                    },
                })
            }
            TokenKind::TemplateNoSub => {
                // Simple template literal without interpolation
                Ok(Expr::TemplateLiteral {
                    quasis: vec![t.literal.clone().unwrap_or_default()],
                    exprs: vec![],
                    span,
                })
            }
            TokenKind::TemplateHead => {
                // Template literal with interpolation: `text${
                let mut quasis = vec![t.literal.clone().unwrap_or_default()];
                let mut exprs = Vec::new();

                loop {
                    // Parse the expression inside ${}
                    let expr = self.parse_expr()?;
                    exprs.push(expr);

                    // Next token should be TemplateMiddle or TemplateTail
                    let next = self.advance().ok_or("Unexpected EOF in template literal")?;
                    match next.kind {
                        TokenKind::TemplateTail => {
                            quasis.push(next.literal.clone().unwrap_or_default());
                            let end = self.previous_span_end();
                            return Ok(Expr::TemplateLiteral {
                                quasis,
                                exprs,
                                span: Span {
                                    start: span.start,
                                    end,
                                },
                            });
                        }
                        TokenKind::TemplateMiddle => {
                            quasis.push(next.literal.clone().unwrap_or_default());
                            // Continue parsing more expressions
                        }
                        _ => {
                            return Err(format!(
                                "Expected template continuation, got {:?}",
                                next.kind
                            ))
                        }
                    }
                }
            }
            // Include the token span (matching `expect`'s `at {:?}` convention) so error consumers
            // — notably the LSP's `parse_error_pos` — can place the diagnostic at the real location
            // instead of falling back to (0, 0) / top-of-file.
            _ => Err(format!("Unexpected token: {:?} at {:?}", t.kind, t.span)),
        }
    }

    /// Try to parse an arrow function starting with '(' already consumed.
    /// Returns Some(Expr) if successful, None if it's not an arrow function.
    fn try_parse_arrow_function(
        &mut self,
        start_span: &Span,
        async_: bool,
    ) -> Result<Option<Expr>, String> {
        // Save position for backtracking
        let saved_pos = self.pos;
        let pmark = self.pending_defaults.len();

        // Try to parse as arrow function params
        let mut params = Vec::new();
        let mut is_arrow = false;

        // Check for empty params: () => ...
        if matches!(self.peek_kind(), Some(TokenKind::RParen)) {
            self.advance(); // consume )
            if matches!(self.peek_kind(), Some(TokenKind::Arrow)) {
                self.advance(); // consume =>
                is_arrow = true;
            }
        } else {
            // Try to parse params: (x, y), ({ a }), ([a, b]), with optional types/defaults
            let mut params_ok = true;
            loop {
                if matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                    break;
                }
                match self.parse_fun_param() {
                    Ok(param) => params.push(param),
                    Err(_) => {
                        params_ok = false;
                        break;
                    }
                }
                if matches!(self.peek_kind(), Some(TokenKind::Comma)) {
                    self.advance();
                } else {
                    break;
                }
            }
            if params_ok && matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                self.advance(); // consume )
                if matches!(self.peek_kind(), Some(TokenKind::Arrow)) {
                    self.advance(); // consume =>
                    is_arrow = true;
                }
            }
        }

        if !is_arrow {
            // Backtrack - it's not an arrow function
            self.pos = saved_pos;
            self.pending_defaults.truncate(pmark);
            return Ok(None);
        }

        let param_defaults = self.pending_defaults.split_off(pmark);
        let body = self.parse_arrow_body()?;
        let body = if param_defaults.is_empty() {
            body
        } else {
            let block = match body {
                ArrowBody::Block(b) => *b,
                ArrowBody::Expr(e) => {
                    let span = e.span();
                    Statement::Block {
                        statements: vec![Statement::Return { value: Some(*e), span }],
                        span,
                    }
                }
            };
            ArrowBody::Block(Box::new(Self::prepend_param_defaults(block, param_defaults)))
        };
        let end = self.previous_span_end();

        Ok(Some(Expr::ArrowFunction {
            async_,
            params,
            body,
            span: Span {
                start: start_span.start,
                end,
            },
        }))
    }

    /// Parse a `function` EXPRESSION after its `function` token has been consumed (#464):
    /// `[name] (params) [: RetType] { body }`. Lowers to an `ArrowFunction` with a block body so every
    /// backend reuses the existing arrow path. An optional name is parsed for source fidelity but not
    /// bound in scope, so a named function expression cannot yet self-reference by that name (a
    /// documented follow-up). `this`/`arguments` follow arrow semantics — fine for the common callback
    /// / IIFE / assigned-callback uses.
    fn parse_function_expr_tail(
        &mut self,
        start_span: &Span,
        async_: bool,
    ) -> Result<Expr, String> {
        // Optional name (named function expression).
        if matches!(self.peek_kind(), Some(TokenKind::Ident)) {
            self.advance();
        }
        self.expect(TokenKind::LParen)?;
        let pmark = self.pending_defaults.len();
        let mut params = Vec::new();
        while !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
            params.push(self.parse_fun_param()?);
            if !matches!(self.peek_kind(), Some(TokenKind::RParen)) {
                self.expect(TokenKind::Comma)?;
            }
        }
        self.expect(TokenKind::RParen)?;
        let param_defaults = self.pending_defaults.split_off(pmark);
        // Optional return-type annotation (`: T`) — parsed and discarded (ArrowFunction carries none).
        if matches!(self.peek_kind(), Some(TokenKind::Colon)) {
            self.advance();
            self.parse_type_annotation()?;
        }
        let block = Self::prepend_param_defaults(self.parse_block()?, param_defaults);
        let end = self.previous_span_end();
        Ok(Expr::ArrowFunction {
            async_,
            params,
            body: ArrowBody::Block(Box::new(block)),
            span: Span {
                start: start_span.start,
                end,
            },
        })
    }

    /// Parse the body of an arrow function (either expression or block)
    fn parse_arrow_body(&mut self) -> Result<ArrowBody, String> {
        if matches!(self.peek_kind(), Some(TokenKind::LBrace)) {
            // Block body
            let block = self.parse_block()?;
            Ok(ArrowBody::Block(Box::new(block)))
        } else {
            // Expression body
            let expr = self.parse_expr()?;
            Ok(ArrowBody::Expr(Box::new(expr)))
        }
    }

    fn previous_span_end(&self) -> (usize, usize) {
        if self.pos > 0 && self.pos <= self.tokens.len() {
            self.tokens[self.pos - 1].span.end
        } else {
            (1, 1)
        }
    }

    /// Parse JSX element: <Tag props>children</Tag> or <Tag props />
    /// Caller has already consumed <.
    fn parse_jsx_element(&mut self, start: (usize, usize)) -> Result<Expr, String> {
        let tag_tok = self.expect(TokenKind::Ident)?;
        let tag = tag_tok.literal.clone().ok_or("Expected tag name")?;
        let tag_span = Span {
            start: tag_tok.span.start,
            end: tag_tok.span.end,
        };

        let mut props = Vec::new();
        loop {
            match self.peek_kind() {
                Some(TokenKind::Slash) => {
                    // Self-closing: />
                    self.advance();
                    self.expect(TokenKind::Gt)?;
                    let end = self.previous_span_end();
                    return Ok(Expr::JsxElement {
                        tag,
                        tag_span,
                        close_tag_span: None,
                        props,
                        children: vec![],
                        span: Span { start, end },
                    });
                }
                Some(TokenKind::Gt) => break,
                Some(TokenKind::Spread) => {
                    self.advance(); // ...
                    let expr = self.parse_expr()?;
                    self.expect(TokenKind::RBrace)?; // }
                    props.push(JsxProp::Spread(expr));
                }
                // `type` is `TokenKind::Type` but valid as a JSX attr name; see docs/js-emit-philosophy.md.
                Some(TokenKind::Ident) | Some(TokenKind::Type) => {
                    let name_tok = self.advance().unwrap();
                    let mut name = name_tok.literal.clone().ok_or("Expected attr name")?;
                    // Hyphenated names (`aria-hidden`, `data-id`, `stroke-width`) lex as
                    // word `-` word; join the parts while they touch with no whitespace.
                    let mut end = name_tok.span.end;
                    while let (Some(dash), Some(part)) =
                        (self.tokens.get(self.pos), self.tokens.get(self.pos + 1))
                    {
                        let word = part.literal.as_deref().filter(|w| {
                            w.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                        });
                        let touching = dash.span.start == end && part.span.start == dash.span.end;
                        let Some(word) = word.filter(|_| dash.kind == TokenKind::Minus && touching)
                        else {
                            break;
                        };
                        name = format!("{}-{}", name, word).into();
                        end = part.span.end;
                        self.pos += 2;
                    }
                    if matches!(self.peek_kind(), Some(TokenKind::Assign)) {
                        self.advance(); // =
                        let value = if matches!(self.peek_kind(), Some(TokenKind::LBrace)) {
                            self.advance(); // {
                            let expr = self.parse_expr()?;
                            self.expect(TokenKind::RBrace)?; // }
                            JsxAttrValue::Expr(expr)
                        } else {
                            let s = self
                                .expect(TokenKind::String)?
                                .literal
                                .clone()
                                .ok_or("Expected string")?;
                            JsxAttrValue::String(s)
                        };
                        props.push(JsxProp::Attr { name, value });
                    } else {
                        props.push(JsxProp::Attr {
                            name,
                            value: JsxAttrValue::ImplicitTrue,
                        });
                    }
                }
                _ => {
                    return Err(format!(
                        "Unexpected token in JSX props: {:?}",
                        self.peek_kind()
                    ))
                }
            }
        }
        self.advance(); // consume >

        let (children, close_tag_span) = self.parse_jsx_children(&tag)?;
        let end = self.previous_span_end();
        Ok(Expr::JsxElement {
            tag,
            tag_span,
            close_tag_span,
            props,
            children,
            span: Span { start, end },
        })
    }

    fn token_as_jsx_text(kind: TokenKind) -> Option<&'static str> {
        use TokenKind::*;
        match kind {
            Not => Some("!"),
            Question => Some("?"),
            Dot => Some("."),
            Comma => Some(","),
            Colon => Some(":"),
            Semicolon => Some(";"),
            Plus => Some("+"),
            Minus => Some("-"),
            Star => Some("*"),
            Slash => Some("/"),
            Percent => Some("%"),
            Eq | Assign => Some("="),
            Gt => Some(">"),
            Le => Some("<="),
            Ge => Some(">="),
            Ne => Some("!="),
            StrictEq => Some("==="),
            StrictNe => Some("!=="),
            BitAnd => Some("&"),
            BitOr => Some("|"),
            BitXor => Some("^"),
            BitNot => Some("~"),
            And => Some("&&"),
            Or => Some("||"),
            LParen => Some("("),
            RParen => Some(")"),
            LBracket => Some("["),
            RBracket => Some("]"),
            PlusPlus => Some("++"),
            MinusMinus => Some("--"),
            StarStar => Some("**"),
            Arrow => Some("=>"),
            OptionalChain => Some("?."),
            NullishCoalesce => Some("??"),
            Shl => Some("<<"),
            Shr => Some(">>"),
            _ => None,
        }
    }

    /// Merge text. Add space between words (Ident/Number/String); no space before/after punctuation.
    fn push_or_merge_text(&self, children: &mut Vec<JsxChild>, s: Arc<str>, is_punctuation: bool) {
        if let Some(JsxChild::Text(prev)) = children.last() {
            let sep = if is_punctuation { "" } else { " " };
            let merged = format!("{}{}{}", prev.as_ref(), sep, s.as_ref());
            let last = children.len() - 1;
            children[last] = JsxChild::Text(Arc::from(merged.as_str()));
        } else {
            children.push(JsxChild::Text(s));
        }
    }

    /// Parse JSX children until </Tag> or </>
    fn parse_jsx_children(
        &mut self,
        close_tag: &str,
    ) -> Result<(Vec<JsxChild>, Option<Span>), String> {
        let mut children = Vec::new();
        loop {
            match self.peek_kind() {
                None => return Err("Unexpected EOF in JSX".to_string()),
                Some(TokenKind::Lt) => {
                    let next = self.tokens.get(self.pos + 1);
                    if let Some(t) = next {
                        if t.kind == TokenKind::Slash {
                            // </ closing tag
                            self.advance(); // <
                            self.advance(); // /
                            let name_tok = self.expect(TokenKind::Ident)?;
                            let name = name_tok.literal.clone().ok_or("Expected tag name")?;
                            let close_tag_span = Span {
                                start: name_tok.span.start,
                                end: name_tok.span.end,
                            };
                            if name.as_ref() != close_tag {
                                return Err(format!(
                                    "Mismatched JSX tag: expected </{}> got </{}>",
                                    close_tag, name
                                ));
                            }
                            self.expect(TokenKind::Gt)?; // >
                            return Ok((children, Some(close_tag_span)));
                        }
                        if t.kind == TokenKind::Gt {
                            return Err("Unexpected <> in JSX children".to_string());
                        }
                    }
                    // <Tag - nested element
                    let nested_start = self.peek().unwrap().span.start;
                    self.advance(); // <
                    let elem = self.parse_jsx_element(nested_start)?;
                    children.push(JsxChild::Expr(elem));
                }
                Some(TokenKind::LBrace) => {
                    self.advance(); // {
                    let expr = self.parse_expr()?;
                    self.expect(TokenKind::RBrace)?; // }
                    children.push(JsxChild::Expr(expr));
                }
                Some(TokenKind::JsxText) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::String) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::Number) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::Ident) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(k) => {
                    if let Some(s) = Self::token_as_jsx_text(k) {
                        self.advance();
                        self.push_or_merge_text(&mut children, Arc::from(s), true);
                    } else {
                        return Err(format!("Unexpected token in JSX children: {:?}", k));
                    }
                }
            }
        }
    }

    fn parse_jsx_fragment(&mut self, start: (usize, usize)) -> Result<Expr, String> {
        self.advance(); // consume >
        let mut children = Vec::new();
        loop {
            match self.peek_kind() {
                None => return Err("Unexpected EOF in JSX fragment".to_string()),
                Some(TokenKind::Lt) => {
                    let next = self.tokens.get(self.pos + 1);
                    if let Some(t) = next {
                        if t.kind == TokenKind::Slash {
                            // </
                            let next2 = self.tokens.get(self.pos + 2);
                            if let Some(t2) = next2 {
                                if t2.kind == TokenKind::Gt {
                                    // </>
                                    self.advance();
                                    self.advance();
                                    self.advance();
                                    let end = self.previous_span_end();
                                    return Ok(Expr::JsxFragment {
                                        children,
                                        span: Span { start, end },
                                    });
                                }
                            }
                            return Err("Expected </> to close fragment".to_string());
                        }
                    }
                    let nested_start = self.peek().unwrap().span.start;
                    self.advance(); // <
                    let elem = self.parse_jsx_element(nested_start)?;
                    children.push(JsxChild::Expr(elem));
                }
                Some(TokenKind::LBrace) => {
                    self.advance();
                    let expr = self.parse_expr()?;
                    self.expect(TokenKind::RBrace)?;
                    children.push(JsxChild::Expr(expr));
                }
                Some(TokenKind::JsxText) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::String) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::Number) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(TokenKind::Ident) => {
                    let t = self.advance().unwrap();
                    let s = t.literal.clone().unwrap_or_default();
                    if !s.is_empty() {
                        self.push_or_merge_text(&mut children, s, false);
                    }
                }
                Some(k) => {
                    if let Some(s) = Self::token_as_jsx_text(k) {
                        self.advance();
                        self.push_or_merge_text(&mut children, Arc::from(s), true);
                    } else {
                        return Err(format!("Unexpected token in JSX fragment: {:?}", k));
                    }
                }
            }
        }
    }
}

// Helper to get span from Expr. Uses trait so ExprSpan is referenced.
trait ExprSpan {
    fn span(&self) -> Span;
}

#[inline(always)]
fn expr_span(e: &impl ExprSpan) -> Span {
    e.span()
}

impl ExprSpan for Expr {
    fn span(&self) -> Span {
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
