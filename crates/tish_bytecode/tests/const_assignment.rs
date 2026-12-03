//! #780: a write to a `const` is a compile error on the VM, naming the binding and its position.

use tishlang_bytecode::compile;

fn compile_src(src: &str) -> Result<(), String> {
    let prog = tishlang_parser::parse(src).expect("parse");
    compile(&prog).map(|_| ()).map_err(|e| e.to_string())
}

#[test]
fn write_to_const_is_rejected() {
    let err = compile_src("const x = 1\nx = 2\n").unwrap_err();
    assert!(err.contains("Cannot assign to const variable: x"), "{err}");
    let err = compile_src("const n = 1\nfn f() { n += 1 }\n").unwrap_err();
    assert!(err.contains("Cannot assign to const variable: n"), "{err}");
}

#[test]
fn shadowing_let_is_not_a_const_write() {
    compile_src("const x = 1\nfn f() { let x = 0\n x = 2\n return x }\nconsole.log(f())\n")
        .expect("inner let shadows the const");
    compile_src("const o = { a: 1 }\no.a = 2\n").expect("a property write is not a rebind");
}
