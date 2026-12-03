//! Optional chains (#788).
//!
//! `a?.b.c()` short-circuits as a whole: when `a` is null, the chain's value is `null` and nothing
//! after `?.` runs (`.c` is not read and `c()` is not called). A chain is the run of member reads,
//! index reads and calls in object / callee position that ends at the outermost of them, its
//! *root*. Arguments, computed keys and index expressions are separate expressions with their own
//! chains.
//!
//! The AST keeps the syntax as written (`Member { optional: true, .. }`); each backend implements the
//! short-circuit at the chain's root.

use crate::Expr;

/// Whether `e` is a link of a chain: a member read, an index read or a call.
pub fn is_chain_link(e: &Expr) -> bool {
    matches!(e, Expr::Member { .. } | Expr::Index { .. } | Expr::Call { .. })
}

/// Whether the chain ending at `e` contains a `?.` link, so `e` is a chain root that may
/// short-circuit. `false` for anything that is not a chain link.
pub fn chain_has_optional(e: &Expr) -> bool {
    let mut cur = e;
    loop {
        cur = match cur {
            Expr::Member { optional: true, .. } | Expr::Index { optional: true, .. } => return true,
            Expr::Member { object, .. } | Expr::Index { object, .. } => object,
            Expr::Call { callee, .. } => callee,
            _ => return false,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemberProp, Span};
    use std::sync::Arc;

    fn ident(n: &str) -> Expr {
        Expr::Ident { name: Arc::from(n), span: Span::default() }
    }

    fn member(object: Expr, name: &str, optional: bool) -> Expr {
        Expr::Member {
            object: Box::new(object),
            prop: MemberProp::Name { name: Arc::from(name), span: Span::default() },
            optional,
            span: Span::default(),
        }
    }

    fn call(callee: Expr, args: Vec<crate::CallArg>) -> Expr {
        Expr::Call { callee: Box::new(callee), args, span: Span::default() }
    }

    #[test]
    fn finds_optional_links_in_object_and_callee_position_only() {
        // n?.a.b()
        assert!(chain_has_optional(&call(member(member(ident("n"), "a", true), "b", false), vec![])));
        // n.a.b
        assert!(!chain_has_optional(&member(member(ident("n"), "a", false), "b", false)));
        // f(n?.a): the argument is its own chain
        let arg = crate::CallArg::Expr(member(ident("n"), "a", true));
        assert!(!chain_has_optional(&call(ident("f"), vec![arg])));
        assert!(!chain_has_optional(&ident("n")));
    }
}
