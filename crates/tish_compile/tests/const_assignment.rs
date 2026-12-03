//! #780: a write to a `const` is a Tish compile error on native, not rustc's E0594.

use tishlang_compile::compile;

#[test]
fn write_to_const_is_a_tish_error() {
    let prog = tishlang_parser::parse("const x = 1\nx = 2\n").expect("parse");
    let err = compile(&prog).expect_err("const write must not compile");
    assert!(err.to_string().contains("Cannot assign to const variable: x"), "{err}");
}
