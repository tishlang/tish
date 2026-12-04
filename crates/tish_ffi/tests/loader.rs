//! End-to-end B2 validation: build the fixture cdylib, `load_module` it, and call its exports
//! through the wrapped `Value::native` shims — exercising the whole load → register → marshal path
//! with a real `dlopen`'d artifact (not a same-binary function pointer).

#![cfg(not(target_arch = "wasm32"))]

use std::path::PathBuf;
use std::process::Command;

use tishlang_core::Value;

fn build_and_locate_fixture() -> PathBuf {
    let manifest = format!(
        "{}/tests/fixtures/testmod/Cargo.toml",
        env!("CARGO_MANIFEST_DIR")
    );
    // #804: every test (its own process under nextest) rebuilds this one fixture. Serialise the
    // builds, and load a per-process copy so a concurrent rebuild can't replace the file mid-dlopen.
    let target = format!("{}/tests/fixtures/testmod/target", env!("CARGO_MANIFEST_DIR"));
    std::fs::create_dir_all(&target).expect("create fixture target dir");
    let lock = std::fs::File::create(format!("{target}/.test-build.lock")).expect("lock file");
    lock.lock().expect("lock fixture build");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--release", "--manifest-path", &manifest])
        .status()
        .expect("spawn cargo to build fixture cdylib");
    assert!(status.success(), "fixture cdylib build failed");

    let dir = format!(
        "{}/tests/fixtures/testmod/target/release",
        env!("CARGO_MANIFEST_DIR")
    );
    let built = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {dir}: {e}"))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.contains("tish_ffi_testmod")
                && matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("dylib") | Some("so") | Some("dll")
                )
        })
        .expect("built cdylib artifact (lib*.{dylib,so} / *.dll)");
    let copy_dir = format!("{target}/loaded");
    std::fs::create_dir_all(&copy_dir).expect("create copy dir");
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let copy = PathBuf::from(copy_dir).join(format!(
        "{}-{n}-{}",
        std::process::id(),
        built.file_name().unwrap().to_string_lossy()
    ));
    std::fs::copy(&built, &copy).expect("copy fixture cdylib");
    copy
}

#[test]
fn load_and_call_real_cdylib() {
    let lib = build_and_locate_fixture();
    let module = tishlang_ffi::load_module(lib.to_str().unwrap())
        .unwrap_or_else(|e| panic!("load_module: {e}"));

    // `triple(7) === 21`
    match module.get("triple") {
        Some(Value::Function(f)) => match f.call(&[Value::Number(7.0)]) {
            Value::Number(n) => assert_eq!(n, 21.0),
            other => panic!("triple(7) = {other:?}"),
        },
        other => panic!("triple export = {other:?}"),
    }

    // `make_pair(1, 2)` builds an array of length 2 inside the extension, via the C ABI.
    match module.get("make_pair") {
        Some(Value::Function(f)) => match f.call(&[Value::Number(1.0), Value::Number(2.0)]) {
            Value::Array(a) => assert_eq!(a.borrow().len(), 2),
            other => panic!("make_pair = {other:?}"),
        },
        other => panic!("make_pair export = {other:?}"),
    }
}

// #711: repeated loads of one library — including under a distinct spelling of its path — must
// hit the process-global cache rather than dlopen (and leak) a fresh mapping per call.
#[test]
fn repeated_loads_share_one_cache_entry() {
    let lib = build_and_locate_fixture();
    let first = tishlang_ffi::load_module(lib.to_str().unwrap())
        .unwrap_or_else(|e| panic!("first load_module: {e}"));
    let cached_modules = tishlang_ffi::loaded_module_count();

    // Same file, different spelling: `<dir>/./<name>` canonicalizes to the same resolved path.
    let respelled = lib
        .parent()
        .expect("fixture path has a parent")
        .join(".")
        .join(lib.file_name().expect("fixture path has a file name"));
    let second = tishlang_ffi::load_module(respelled.to_str().unwrap())
        .unwrap_or_else(|e| panic!("re-spelled load_module: {e}"));
    assert_eq!(
        tishlang_ffi::loaded_module_count(),
        cached_modules,
        "a re-spelled path of an already-loaded library must not add a cache entry"
    );

    // Exports wrapped from the cached copy still call through correctly.
    for module in [&first, &second] {
        match module.get("triple") {
            Some(Value::Function(f)) => match f.call(&[Value::Number(7.0)]) {
                Value::Number(n) => assert_eq!(n, 21.0),
                other => panic!("triple(7) = {other:?}"),
            },
            other => panic!("triple export = {other:?}"),
        }
    }
}
