//! Build native binary via cargo (interim path until Cranelift backend is ready).

use std::fs;
use std::path::{Path, PathBuf};

use tishlang_compile::ResolvedNativeModule;

use crate::config::{NativeArtifact, NativeBuildConfig};

/// `tishlang_runtime` Cargo feature names (subset of CLI / compile feature names).
const RUNTIME_CARGO_FEATURES: &[&str] = &[
    "http",
    "http-hyper",
    "http-io-uring",
    "fs",
    "process",
    "timers",
    "promise",
    "regex",
    "ws",
    "tty",
    "pty",
    "net",
    "encoding",
    "crypto",
    "zip",
    "ffi",
];

/// Map CLI/compile features to flags passed to `tishlang_runtime` in the temp crate's Cargo.toml.
/// `full` enables every optional runtime capability (matches `tish build --feature full` / LANGUAGE.md).
fn runtime_features_for_cargo(features: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for f in features {
        if f == "full" {
            for name in RUNTIME_CARGO_FEATURES {
                if !out.iter().any(|x: &String| x == *name) {
                    out.push((*name).to_string());
                }
            }
            continue;
        }
        if RUNTIME_CARGO_FEATURES.contains(&f.as_str()) && !out.contains(f) {
            out.push(f.clone());
        }
    }
    out
}

/// `[profile.release]` for nested `cargo build` of generated crates.
///
/// - default: fat LTO, one codegen unit — smallest and fastest binary, slowest to produce (the
///   final link is single-threaded and dominates a warm build of a large app).
/// - `TISH_FAST_NATIVE_BUILD=1`: iteration profile, no LTO, opt-level 1.
/// - `TISH_NATIVE_THIN_LTO=1`: thin LTO over 8 codegen units — keeps most of fat's size/speed win
///   while letting rustc parallelise the link. Same trade the GBA path offers via
///   `TISH_GBA_THIN_LTO`; for desktop apps this is the CI-friendly shipping profile.
fn nested_release_profile_toml() -> &'static str {
    if std::env::var("TISH_FAST_NATIVE_BUILD").as_deref() == Ok("1") {
        r#"[profile.release]
opt-level = 1
lto = "off"
codegen-units = 16
incremental = true
strip = false
debug = 0
panic = "abort"
"#
    } else if std::env::var("TISH_NATIVE_THIN_LTO").as_deref() == Ok("1") {
        r#"[profile.release]
strip = true
panic = "abort"
codegen-units = 8
lto = "thin"
"#
    } else {
        r#"[profile.release]
# Reduce binary size: strip symbols, abort on panic (no unwinding), single codegen unit
strip = true
panic = "abort"
codegen-units = 1
lto = "fat"
"#
    }
}

/// Inject `mod generated_native;` after the crate attribute so the binary crate can call `crate::generated_native::…`.
fn inject_generated_native_mod(rust_code: &str) -> String {
    if let Some(pos) = rust_code.find("\n\n") {
        let (a, b) = rust_code.split_at(pos + 2);
        format!("{}mod generated_native;\n{}", a, b)
    } else {
        format!("{}\n\nmod generated_native;\n", rust_code)
    }
}

/// Whether to embed mimalloc as the `#[global_allocator]` of rust-AOT BINARY output. tish workloads
/// are allocation-bound (a sampling profile of object/array code spends most time in malloc/free — see
/// `docs/perf.md`); mimalloc gives ~20% on object/array/bundle code, the same lever as the `tish` CLI's
/// own `fast-alloc` and the reason JSC ships bmalloc. Default ON; `TISH_NATIVE_FAST_ALLOC=0` opts out
/// (e.g. a target whose C toolchain can't build mimalloc). Callers also skip it for staticlib output (a
/// library does not own the final program's allocator) and cross builds (avoid cross-compiling C).
fn fast_alloc_enabled() -> bool {
    std::env::var("TISH_NATIVE_FAST_ALLOC")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// Insert a mimalloc `#[global_allocator]` into the generated crate root, after the leading
/// `#![allow(...)]` inner attribute (mirrors [`inject_generated_native_mod`]; an inner attribute must
/// precede any item, and the codegen emits exactly one — `#![allow(unused, non_snake_case)]`).
fn inject_global_allocator(rust_code: &str) -> String {
    const STMT: &str =
        "#[global_allocator]\nstatic TISH_GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;\n\n";
    if let Some(pos) = rust_code.find("\n\n") {
        let (a, b) = rust_code.split_at(pos + 2);
        format!("{a}{STMT}{b}")
    } else {
        format!("{rust_code}\n\n{STMT}")
    }
}

pub(crate) fn rust_code_needs_tokio(rust_code: &str) -> bool {
    rust_code.contains("#[tokio::main]") || rust_code.contains("tokio::runtime::Runtime")
}

pub fn build_via_cargo(
    rust_code: &str,
    native_modules: Vec<ResolvedNativeModule>,
    output_path: &Path,
    features: &[String],
    extra_dependencies_toml: &str,
    generated_native_rs: Option<&str>,
    project_root: Option<&Path>,
) -> Result<(), String> {
    build_via_cargo_with_config(
        rust_code,
        native_modules,
        output_path,
        features,
        extra_dependencies_toml,
        generated_native_rs,
        project_root,
        &NativeBuildConfig::desktop(),
    )
}

#[allow(clippy::too_many_arguments)] // orthogonal cargo build inputs; bundling would just relocate the same fields
pub fn build_via_cargo_with_config(
    rust_code: &str,
    native_modules: Vec<ResolvedNativeModule>,
    output_path: &Path,
    features: &[String],
    extra_dependencies_toml: &str,
    generated_native_rs: Option<&str>,
    project_root: Option<&Path>,
    build_config: &NativeBuildConfig,
) -> Result<(), String> {
    if build_config.artifact == NativeArtifact::GbaRom {
        return build_gba_rom(
            rust_code,
            native_modules,
            output_path,
            extra_dependencies_toml,
            generated_native_rs,
            project_root,
        );
    }
    if build_config.artifact == NativeArtifact::RustLib {
        return emit_rust_lib_crate(
            rust_code,
            native_modules,
            output_path,
            features,
            extra_dependencies_toml,
            generated_native_rs,
            project_root,
        );
    }

    let out_stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("tish_out");
    let cargo_name = tishlang_build_utils::cargo_target_name(out_stem);
    // With a persistent target dir the generated crate keeps one directory per output, so cargo's
    // incremental cache (keyed by the package path) is reused; see `stable_build_dir`.
    let stable = shared_native_target_dir();
    let (build_dir, _build_lock) = match &stable {
        Some(t) => stable_build_dir(t, out_stem, output_path)?,
        None => (tishlang_build_utils::create_build_dir("tish_build", out_stem)?, None),
    };

    let runtime_path = tishlang_build_utils::find_runtime_path_for_project(project_root)?;

    let runtime_features = runtime_features_for_cargo(features);
    let runtime_refs: Vec<&str> = runtime_features.iter().map(String::as_str).collect();
    let features_str = if runtime_refs.is_empty() {
        String::new()
    } else {
        format!(", features = {:?}", runtime_refs)
    };

    let needs_tokio = rust_code_needs_tokio(rust_code);
    let tokio_dep = if needs_tokio {
        "\ntokio = { version = \"1\", features = [\"rt-multi-thread\", \"macros\"] }\n"
    } else {
        ""
    };

    let native_deps: String = native_modules
        .iter()
        .filter(|m| m.use_path_dependency)
        .map(|m| {
            let path = m.crate_path.display().to_string().replace('\\', "/");
            format!("{} = {{ path = {:?} }}\n", m.package_name, path)
        })
        .collect();

    let mut more_deps = String::new();
    more_deps.push_str(tokio_dep);
    if !native_deps.is_empty() {
        more_deps.push_str(&format!("\n{}", native_deps));
    }
    if !extra_dependencies_toml.trim().is_empty() {
        more_deps.push_str(&format!("\n{}", extra_dependencies_toml));
    }

    let rust_main = if generated_native_rs.is_some() {
        inject_generated_native_mod(rust_code)
    } else {
        rust_code.to_string()
    };

    // mimalloc as the program's global allocator — binary output only (a staticlib does not own the
    // allocator), native or another macOS slice only (the host clang builds mimalloc's C for both
    // Mac architectures; other cross targets are skipped). Adds one cached dep + a global_alloc
    // statement; semantically transparent. `TISH_NATIVE_FAST_ALLOC=0` opts out.
    let use_fast_alloc = fast_alloc_enabled()
        && build_config.artifact != NativeArtifact::StaticLib
        && build_config.artifact != NativeArtifact::FfiModule
        && build_config
            .cargo_target
            .as_deref()
            .map_or(true, |t| cfg!(target_os = "macos") && t.ends_with("-apple-darwin"));
    if build_config.artifact == NativeArtifact::FfiModule {
        more_deps.push_str(&ffi_guest_dep_toml(&runtime_path)?);
    }
    if use_fast_alloc {
        more_deps.push_str("\nmimalloc = \"0.1\"\n");
    }
    let rust_main = if use_fast_alloc {
        inject_global_allocator(&rust_main)
    } else {
        rust_main
    };

    let ui_dep = ui_dep_toml(&runtime_path, rust_code);

    let profile = nested_release_profile_toml();
    let is_lib_artifact = matches!(
        build_config.artifact,
        NativeArtifact::StaticLib | NativeArtifact::FfiModule
    );
    let src_file = if is_lib_artifact { "lib.rs" } else { "main.rs" };
    let crate_section = if is_lib_artifact {
        let crate_type = if build_config.artifact == NativeArtifact::FfiModule {
            "cdylib"
        } else {
            "staticlib"
        };
        format!(
            r#"[lib]
name = "{}"
crate-type = ["{}"]
path = "src/lib.rs"

"#,
            cargo_name, crate_type
        )
    } else {
        format!(
            r#"[[bin]]
name = "{}"
path = "src/main.rs"

"#,
            cargo_name
        )
    };
    let cargo_toml = format!(
        r#"[package]
name = "tish_output"
version = "0.1.0"
edition = "2021"

# Standalone: the build dir can sit inside a Cargo workspace (TISH_NATIVE_TARGET_DIR under a
# repo's target/), which must not try to absorb this generated crate.
[workspace]

{}{}
[dependencies]
{}
{}{}{}"#,
        crate_section,
        profile,
        runtime_dep_toml(&runtime_path, &features_str),
        more_deps,
        ui_dep,
        if released_compiler_version().is_some() {
            String::new()
        } else {
            tishlang_patch_section(&runtime_path, &more_deps)
        }
    );

    write_if_changed(&build_dir.join("Cargo.toml"), &cargo_toml)
        .map_err(|e| format!("Cannot write Cargo.toml: {}", e))?;
    if let Some(gen) = generated_native_rs {
        write_if_changed(&build_dir.join("src/generated_native.rs"), gen)
            .map_err(|e| format!("Cannot write generated_native.rs: {}", e))?;
    }
    write_if_changed(&build_dir.join("src").join(src_file), &rust_main)
        .map_err(|e| format!("Cannot write {}: {}", src_file, e))?;

    let target_dir = native_target_dir(&runtime_path);
    let cross = build_config.cargo_target.as_deref();
    let release_sub = if let Some(triple) = cross {
        format!("{triple}/release")
    } else {
        "release".to_string()
    };
    let binary_dir = target_dir
        .as_ref()
        .map(|t| t.join(&release_sub))
        .unwrap_or_else(|| build_dir.join("target").join(&release_sub));

    tishlang_build_utils::run_cargo_build(&build_dir, target_dir.as_deref(), cross)?;

    let artifact = match build_config.artifact {
        NativeArtifact::StaticLib => {
            tishlang_build_utils::find_release_staticlib(&binary_dir, &cargo_name)?
        }
        NativeArtifact::FfiModule => find_release_cdylib(&binary_dir, &cargo_name)?,
        _ => tishlang_build_utils::find_release_binary(&binary_dir, &cargo_name)?,
    };
    let target = if build_config.artifact == NativeArtifact::FfiModule {
        output_path.to_path_buf()
    } else if build_config.artifact == NativeArtifact::StaticLib {
        if output_path.extension().is_some_and(|e| e == "a") {
            output_path.to_path_buf()
        } else if output_path.to_string_lossy().ends_with('/') || output_path.is_dir() {
            output_path.join(format!("lib{out_stem}.a"))
        } else {
            output_path.with_extension("a")
        }
    } else {
        tishlang_build_utils::resolve_output_path(output_path, out_stem)
    };
    tishlang_build_utils::copy_binary_to_output(&artifact, &target)?;

    if stable.is_none() {
        cleanup_build_dir(&build_dir);
    }
    Ok(())
}

/// The generated crate's directory under a persistent `TISH_NATIVE_TARGET_DIR`:
/// `<target>/tish-src/<stem>-<hash of the output path>`, the same on every build of that output.
///
/// Cargo keys a package's incremental cache by its path, so the per-process temp dir made every
/// build compile the generated `main.rs` from scratch: minutes for a large app, against seconds
/// for an incremental rebuild. Two builds of the same output take turns on the returned lock
/// (held until it is dropped); different outputs get different directories.
fn stable_build_dir(
    target: &Path,
    out_stem: &str,
    output_path: &Path,
) -> Result<(PathBuf, Option<fs::File>), String> {
    use std::hash::{Hash, Hasher};
    let abs = std::path::absolute(output_path).unwrap_or_else(|_| output_path.to_path_buf());
    let mut h = std::hash::DefaultHasher::new();
    abs.hash(&mut h);
    let dir = target
        .join("tish-src")
        .join(format!("{out_stem}-{:016x}", h.finish()));
    fs::create_dir_all(dir.join("src")).map_err(|e| format!("Cannot create build dir: {}", e))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".lock"))
        .map_err(|e| format!("Cannot open the build dir lock: {}", e))?;
    lock.lock()
        .map_err(|e| format!("Cannot lock the build dir: {}", e))?;
    Ok((dir, Some(lock)))
}

/// Write `contents` unless the file already holds exactly that, so an unchanged file keeps its
/// mtime and cargo's fingerprint.
fn write_if_changed(path: &Path, contents: &str) -> std::io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == contents.as_bytes()) {
        return Ok(());
    }
    fs::write(path, contents)
}

/// The built `cdylib` for `cargo_name` under `dir` (`lib<name>.dylib` / `lib<name>.so` / `<name>.dll`).
fn find_release_cdylib(dir: &Path, cargo_name: &str) -> Result<PathBuf, String> {
    let candidates = [
        format!("lib{cargo_name}.dylib"),
        format!("lib{cargo_name}.so"),
        format!("{cargo_name}.dll"),
    ];
    candidates
        .iter()
        .map(|c| dir.join(c))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("Built cdylib not found in {} (looked for {:?})", dir.display(), candidates))
}

/// Read the agb version the facade pins, from `<facade>/Cargo.toml`. This keeps the generated ROM
/// crate's agb in lockstep with the facade's (the single source of truth) — see [`build_gba_rom`].
/// Matches an `agb = "X"` or `agb = { version = "X", … }` line; `None` if absent (caller falls back).
fn read_facade_agb_version(facade_path: &Path) -> Option<String> {
    let toml = fs::read_to_string(facade_path.join("Cargo.toml")).ok()?;
    for line in toml.lines() {
        // Require the key to be exactly `agb` (not `agb_foo`): after `agb`, the next non-space
        // token must be `=`.
        let Some(after_key) = line.trim_start().strip_prefix("agb") else {
            continue;
        };
        let Some(after_eq) = after_key.trim_start().strip_prefix('=') else {
            continue;
        };
        // Take the first double-quoted string (the version, in either the bare or table form).
        let rest = after_eq.trim_start();
        if let Some(start) = rest.find('"') {
            if let Some(len) = rest[start + 1..].find('"') {
                return Some(rest[start + 1..start + 1 + len].to_string());
            }
        }
    }
    None
}

/// Cargo `[profile.*]` blocks for the nested GBA crate.
///
/// #581 — the default used to be `lto = "fat"` + `codegen-units = 1`, which dominates wall-clock on
/// the ~20k-line `run()` a real game generates, and every `tish build --target gba` paid it. Thin
/// LTO across 8 CGUs keeps most of the size/speed win and lets rustc parallelize; fat LTO stays one
/// env var away for a ship build.
///
/// Env knobs (checked here, not by cargo):
/// - `TISH_FAST_NATIVE_BUILD=1` — iteration profile: no LTO, opt-level 1, many codegen-units.
///   Same flag as desktop native; use this for day-to-day GBA work.
/// - `TISH_GBA_FAT_LTO=1` — old ship profile: fat LTO + single CGU (slow; smallest/fastest ROM).
/// - default — thin LTO, opt-level 3, 8 CGUs, no debuginfo. Much faster than fat LTO while still
///   producing a solid ROM.
/// - `TISH_GBA_DEBUG=1` — keep debuginfo in the release profile (slower link; for mgba backtraces).
fn gba_cargo_profiles_toml() -> String {
    let debug = if std::env::var("TISH_GBA_DEBUG").as_deref() == Ok("1") {
        "true"
    } else {
        "false"
    };
    if std::env::var("TISH_FAST_NATIVE_BUILD").as_deref() == Ok("1") {
        return format!(
            r#"[profile.dev]
opt-level = 1
debug = {debug}

[profile.dev.build-override]
opt-level = 1

[profile.release]
opt-level = 1
lto = "off"
codegen-units = 16
incremental = true
debug = {debug}
panic = "abort"

[profile.release.build-override]
opt-level = 1
"#
        );
    }
    // ⚠️ THIN LTO IS OPT-IN, AND THE REASON IS STACK, NOT SPEED. Less inlining means bigger frames,
    // and a GBA has 32 KB of IWRAM for the whole stack. Measured on tish-gba's examples/ffta, same
    // source, cold build dir:
    //
    //     profile   run()     factory   combined   vs 32,512 B usable stack
    //     fat       23,604 +   7,452  =  31,056    fits, 1,456 B spare
    //     thin      25,436 +   9,068  =  34,504    OVER by 1,992 B
    //
    // And it does not trap. The deepest SP under thin is 0x02FFF838; the GBA mirrors EWRAM every
    // 256 KB, so that aliases 0x0203F838 — the top of the heap. The stack writes into allocated
    // memory and the ROM keeps running, which is far worse to diagnose than a crash.
    //
    // The build-time win thin was introduced for is real but example-dependent: on a small ROM
    // (examples/ffta-hud) it was 70s vs 86s with a 37 KB smaller output and byte-identical frames;
    // on ffta itself it was SLOWER, 148s vs 137s. So it is offered, not defaulted.
    if std::env::var("TISH_GBA_THIN_LTO").as_deref() == Ok("1") {
        return format!(
            r#"[profile.dev]
opt-level = 3
debug = {debug}

[profile.dev.build-override]
opt-level = 3

[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 8
debug = {debug}
panic = "abort"

[profile.release.build-override]
opt-level = 3
"#
        );
    }
    // Default: fat LTO, one codegen unit — the smallest frames, which is what fits in IWRAM.
    // `TISH_GBA_FAT_LTO=1` is still accepted and is now a no-op, so existing scripts keep working.
    format!(
        r#"[profile.dev]
opt-level = 3
debug = {debug}

[profile.dev.build-override]
opt-level = 3

[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
debug = {debug}
panic = "abort"

[profile.release.build-override]
opt-level = 3
"#
    )
}

/// Read `version = "…"` from the `[package]` section of a crate's `Cargo.toml`.
/// The `tishlang_runtime` dependency line: registry version for a released compiler,
/// local path tree for dev builds.
fn runtime_dep_toml(runtime_path: &str, features_str: &str) -> String {
    if let Some(v) = released_compiler_version() {
        format!("tishlang_runtime = {{ version = {:?}{} }}", v, features_str)
    } else {
        format!(
            "tishlang_runtime = {{ path = {:?}{} }}",
            runtime_path, features_str
        )
    }
}

/// The `tishlang_ffi_guest` dependency line for an FFI module (same source policy as the runtime).
/// A released compiler's module must take it from the registry: as a path it would bring its own
/// path-built `tishlang_core` next to the registry one the runtime uses, and the two `Value` types
/// don't match.
fn ffi_guest_dep_toml(runtime_path: &str) -> Result<String, String> {
    if let Some(v) = released_compiler_version() {
        return Ok(format!("\ntishlang_ffi_guest = {{ version = {:?} }}\n", v));
    }
    let guest_path = Path::new(runtime_path)
        .parent()
        .map(|crates| crates.join("tish_ffi_guest"))
        .ok_or_else(|| format!("Cannot locate tish_ffi_guest next to {}", runtime_path))?;
    Ok(format!(
        "\ntishlang_ffi_guest = {{ path = {:?} }}\n",
        guest_path.display().to_string().replace('\\', "/")
    ))
}

/// The optional `tishlang_ui` dependency line (same source policy as the runtime).
fn ui_dep_toml(runtime_path: &str, rust_code: &str) -> String {
    if !rust_code.contains("tishlang_ui") {
        return String::new();
    }
    if let Some(v) = released_compiler_version() {
        return format!(
            "\ntishlang_ui = {{ version = {:?}, default-features = false, features = [\"runtime\"] }}\n",
            v
        );
    }
    let tish_ui_path = std::path::Path::new(runtime_path)
        .parent()
        .map(|p| p.join("tish_ui"))
        .unwrap_or_default();
    format!(
        "\ntishlang_ui = {{ path = {:?}, default-features = false, features = [\"runtime\"] }}\n",
        tish_ui_path.display().to_string().replace('\\', "/")
    )
}

/// The compiler's own RELEASED version, or None for a dev/workspace build.
///
/// A released compiler is published together with the whole tishlang_* crate family at the
/// SAME version, so generated crates can depend on the runtime from crates.io — one source
/// for every tishlang crate, unified with any published native crate (tishlang_ios,
/// tishlang_desktop, user `cargo:` deps). Dev builds (workspace version 0.x / -dev) keep
/// the local path tree + the [patch.crates-io] pin instead.
fn released_compiler_version() -> Option<&'static str> {
    let v = env!("CARGO_PKG_VERSION");
    if v.starts_with("0.") || v.contains("dev") {
        None
    } else {
        Some(v)
    }
}

/// `[package] name` from a crate dir's Cargo.toml (first table only, like read_crate_version).
fn read_crate_package_name(crate_dir: &Path) -> Option<String> {
    let toml = fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    for line in toml.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                return Some(rest.trim().trim_matches('"').to_string());
            }
        }
        if line.starts_with('[') && !line.starts_with("[package]") {
            break;
        }
    }
    None
}

/// `[patch.crates-io]` section pinning every `tishlang_*` crate in the local runtime tree
/// (the siblings of `runtime_path`) to that tree.
///
/// Why: the generated program depends on `tishlang_runtime` BY PATH, but registry-sourced
/// native crates (`cargo:` deps with a version, published hosts like `tishlang_ios` /
/// `tishlang_desktop`) declare `tishlang_core` / `tishlang_runtime` / `tishlang_ui` BY
/// VERSION. Cargo never unifies a path crate with a registry crate, so the build died with
/// "multiple different versions of crate `tishlang_core`" the moment a published native
/// crate entered the graph — publishing runtimes was pointless. The patch makes the
/// compiler's own tree the single source for every tishlang crate, whatever requested it.
///
/// Emitted whenever the program has ANY extra native dependency: even a path dep (an npm-
/// shipped crate like `@tishlang/tish-ios`) reaches the registry TRANSITIVELY through its own
/// `tishlang_core = "x"` version requirements. Builds with no native deps skip the section so
/// plain programs don't carry "unused patch" warnings.
fn tishlang_patch_section(runtime_path: &str, more_deps: &str) -> String {
    let has_extra_dep = more_deps.lines().any(|l| {
        let l = l.trim();
        !l.is_empty() && l.contains('=') && !l.starts_with('#')
    });
    if !has_extra_dep {
        return String::new();
    }
    // A patch entry only ever applies when the patched source's version SATISFIES the
    // registry requirement it replaces. Dev/workspace trees carry 0.x placeholder
    // versions that can never satisfy a released "3.x" requirement — emitting the
    // patch there does nothing useful and destabilizes resolution for path-dep
    // setups that already work. Only patch from a release-stamped tree.
    let core_dir = Path::new(runtime_path)
        .parent()
        .map(|p| p.join("tish_core"));
    let tree_is_released = core_dir
        .as_deref()
        .and_then(read_crate_version)
        .map(|v| !v.starts_with("0."))
        .unwrap_or(false);
    if !tree_is_released {
        return String::new();
    }
    let Some(crates_dir) = Path::new(runtime_path).parent() else {
        return String::new();
    };
    let Ok(read) = fs::read_dir(crates_dir) else {
        return String::new();
    };
    let mut entries: Vec<(String, String)> = Vec::new();
    for e in read.flatten() {
        let dir = e.path();
        if !dir.join("Cargo.toml").exists() {
            continue;
        }
        let Some(name) = read_crate_package_name(&dir) else {
            continue;
        };
        if !name.starts_with("tishlang_") {
            continue;
        }
        entries.push((name, dir.display().to_string().replace('\\', "/")));
    }
    if entries.is_empty() {
        return String::new();
    }
    entries.sort();
    let mut out = String::from("\n[patch.crates-io]\n");
    for (name, path) in entries {
        out.push_str(&format!("{} = {{ path = {:?} }}\n", name, path));
    }
    out
}

fn read_crate_version(crate_dir: &Path) -> Option<String> {
    let toml = fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    for line in toml.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                return Some(rest.trim().trim_matches('"').to_string());
            }
        }
        // Only the first (package) table — stop before dependency versions.
        if line.starts_with('[') && !line.starts_with("[package]") {
            break;
        }
    }
    None
}

/// `--target rust --emit lib`: write a Cargo **library source crate** to `output_path` and stop.
///
/// This is the one artifact that does not run cargo. The consumer decides what to build it for and
/// how to depend on it, exactly as they would with any other crate — which is the point: it lets a
/// Tish library be consumed from Rust the way `--target js` lets it be consumed from JS.
///
/// The `tishlang_runtime` dependency carries **both** `path` and `version`. Cargo prefers the path
/// locally and falls back to the registry version when the crate is published, so the emitted crate
/// is publishable without a post-processing step.
fn emit_rust_lib_crate(
    rust_code: &str,
    native_modules: Vec<ResolvedNativeModule>,
    output_path: &Path,
    features: &[String],
    extra_dependencies_toml: &str,
    generated_native_rs: Option<&str>,
    project_root: Option<&Path>,
) -> Result<(), String> {
    let crate_name = tishlang_build_utils::cargo_target_name(
        output_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("tish_lib"),
    );
    let runtime_path = tishlang_build_utils::find_runtime_path_for_project(project_root)?;
    let runtime_version = read_crate_version(Path::new(&runtime_path))
        .map(|v| format!(", version = {:?}", v))
        .unwrap_or_default();

    let runtime_features = runtime_features_for_cargo(features);
    let runtime_refs: Vec<&str> = runtime_features.iter().map(String::as_str).collect();
    let features_str = if runtime_refs.is_empty() {
        String::new()
    } else {
        format!(", features = {:?}", runtime_refs)
    };

    let native_deps: String = native_modules
        .iter()
        .filter(|m| m.use_path_dependency)
        .map(|m| {
            let path = m.crate_path.display().to_string().replace('\\', "/");
            format!("{} = {{ path = {:?} }}\n", m.package_name, path)
        })
        .collect();

    let mut more_deps = String::new();
    if !native_deps.is_empty() {
        more_deps.push_str(&format!("\n{}", native_deps));
    }
    if !extra_dependencies_toml.trim().is_empty() {
        more_deps.push_str(&format!("\n{}", extra_dependencies_toml));
    }

    let lib_rs = if generated_native_rs.is_some() {
        inject_generated_native_mod(rust_code)
    } else {
        rust_code.to_string()
    };

    let cargo_toml = format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

[lib]
name = "{name}"
crate-type = ["rlib"]
path = "src/lib.rs"

[dependencies]
tishlang_runtime = {{ path = {runtime:?}{version}{features} }}
{more}"#,
        name = crate_name,
        runtime = runtime_path,
        version = runtime_version,
        features = features_str,
        more = more_deps,
    );

    let src_dir = output_path.join("src");
    fs::create_dir_all(&src_dir)
        .map_err(|e| format!("Cannot create {}: {}", src_dir.display(), e))?;
    fs::write(output_path.join("Cargo.toml"), cargo_toml)
        .map_err(|e| format!("Cannot write Cargo.toml: {}", e))?;
    if let Some(gen) = generated_native_rs {
        fs::write(src_dir.join("generated_native.rs"), gen)
            .map_err(|e| format!("Cannot write generated_native.rs: {}", e))?;
    }
    fs::write(src_dir.join("lib.rs"), lib_rs).map_err(|e| format!("Cannot write lib.rs: {}", e))?;

    println!("Emitted Rust library crate: {}", output_path.display());
    Ok(())
}

/// Build a Game Boy Advance ROM from generated `#![no_std]` Rust.
///
/// Emits an agb-style cargo project (nightly + build-std + `thumbv4t-none-eabi` +
/// `gba.ld`) that links the `tishlang_runtime_gba` facade under the `tishlang_runtime`
/// name (the `package =` rename), builds it, then runs `agb-gbafix` on the ELF.
///
/// Runs its own `cargo build` (NOT `run_cargo_build`) so the `.cargo/config.toml`
/// rustflags (`-Tgba.ld`, `-Ctarget-cpu=arm7tdmi`) apply — `run_cargo_build` sets a
/// `RUSTFLAGS` env that would shadow them.
///
/// Profiles come from [`gba_cargo_profiles_toml`].
fn build_gba_rom(
    rust_code: &str,
    native_modules: Vec<ResolvedNativeModule>,
    output_path: &Path,
    extra_dependencies_toml: &str,
    generated_native_rs: Option<&str>,
    project_root: Option<&Path>,
) -> Result<(), String> {
    use std::process::Command;

    // Locate the facade crate (sibling of tishlang_runtime in the tish workspace).
    let runtime_path = tishlang_build_utils::find_runtime_path_for_project(project_root)?;
    let facade_path = Path::new(&runtime_path)
        .parent()
        .ok_or_else(|| "invalid tishlang_runtime path (no parent)".to_string())?
        .join("tish_runtime_gba");
    if !facade_path.exists() {
        return Err(format!(
            "GBA runtime facade not found at {} (expected the tishlang_runtime_gba crate)",
            facade_path.display()
        ));
    }

    // Single-source the agb version from the facade's own Cargo.toml — the facade is the one crate
    // that actually links agb (its `Fixed`, entry-point, and asset arenas are agb types), so it is
    // the source of truth. The generated ROM crate must depend on the SAME agb: a skew would pull in
    // two agb crates and mismatch types at the sprite-registration boundary. Falls back to a known
    // pin only if the line can't be read (never blocks the build on a parse miss).
    let agb_version = read_facade_agb_version(&facade_path).unwrap_or_else(|| "0.25.0".to_string());

    let out_stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("tish_out");
    let cargo_name = tishlang_build_utils::cargo_target_name(out_stem);

    // Persistent build dir under the project so the (expensive) build-std recompile
    // is cached across runs; the generated Rust stays inspectable.
    let base = project_root
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let build_dir = base.join(".tish").join("gba").join(out_stem);
    fs::create_dir_all(build_dir.join("src"))
        .map_err(|e| format!("Cannot create GBA build dir: {}", e))?;
    fs::create_dir_all(build_dir.join(".cargo"))
        .map_err(|e| format!("Cannot create .cargo dir: {}", e))?;

    // Path dependencies for any `cargo:` native modules the program imported.
    let native_deps: String = native_modules
        .iter()
        .filter(|m| m.use_path_dependency)
        .map(|m| {
            let path = m.crate_path.display().to_string().replace('\\', "/");
            format!("{} = {{ path = {:?} }}\n", m.package_name, path)
        })
        .collect();

    // `cargo:` module path deps arrive via `extra_dependencies_toml`
    // (`tish.rustDependencies`); `native_modules` covers any that use a path dep
    // resolved another way. Both are appended to `[dependencies]`.
    let mut more_deps = native_deps;
    if !extra_dependencies_toml.trim().is_empty() {
        more_deps.push('\n');
        more_deps.push_str(extra_dependencies_toml);
    }

    let facade = facade_path.display().to_string().replace('\\', "/");
    let profiles = gba_cargo_profiles_toml();
    let cargo_toml = format!(
        r#"[package]
name = "tish_output"
version = "0.1.0"
edition = "2021"

# Standalone workspace so a parent Cargo workspace (e.g. the tish-gba repo, when
# the build dir lives under it) doesn't try to absorb this generated crate.
[workspace]

[[bin]]
name = "{cargo_name}"
path = "src/main.rs"

[dependencies]
tishlang_runtime = {{ package = "tishlang_runtime_gba", path = {facade:?} }}
agb = "{agb_version}"
{more_deps}
{profiles}
"#,
    );
    fs::write(build_dir.join("Cargo.toml"), cargo_toml)
        .map_err(|e| format!("Cannot write Cargo.toml: {}", e))?;

    // Inherit the project's toolchain pin when it has one.
    //
    // rustup honours the `rust-toolchain.toml` NEAREST the directory cargo runs in, and this
    // generated file sits in `.tish/gba/<name>/` — so it wins over the pin in the project's own
    // checkout. Writing a bare `channel = "nightly"` here therefore made every GBA build float: the
    // compiler could change under an unchanged checkout, and differ from CI or another machine, with
    // nothing in the source to show it. Inheriting the project's channel makes the checkout the
    // single source of truth; projects without a pin still get `nightly` exactly as before.
    //
    // Only the channel is inherited. `components` stays `rust-src` because that is what build-std
    // needs — copying a project's `clippy`/`rustfmt` entries in would fail the ROM build whenever
    // the pinned toolchain lacks a component the ROM never uses.
    let channel = find_project_toolchain_channel(&base).unwrap_or_else(|| "nightly".to_string());
    fs::write(
        build_dir.join("rust-toolchain.toml"),
        format!(
            "[toolchain]\nchannel = \"{}\"\ncomponents = [\"rust-src\"]\n",
            channel
        ),
    )
    .map_err(|e| format!("Cannot write rust-toolchain.toml: {}", e))?;

    // build-std + target + gba.ld rustflags (agb ships gba.ld via its build.rs).
    fs::write(
        build_dir.join(".cargo").join("config.toml"),
        r#"[unstable]
build-std = ["core", "alloc"]
build-std-features = ["compiler-builtins-mem"]

[build]
target = "thumbv4t-none-eabi"

[target.thumbv4t-none-eabi]
runner = ["mgba-qt", "-C", "logToStdout=1", "-C", "logLevel.gba.debug=127"]
"#,
    )
    .map_err(|e| format!("Cannot write .cargo/config.toml: {}", e))?;

    let rust_main = if generated_native_rs.is_some() {
        inject_generated_native_mod(rust_code)
    } else {
        rust_code.to_string()
    };
    if let Some(gen) = generated_native_rs {
        // The `cargo:` wrapper emits the std header (`std::cell/rc/sync`); map it
        // to the no_std facade equivalents (`alloc` is crate-wide via main.rs's
        // `extern crate alloc`). The module body is otherwise Value-only.
        let gen = gen
            .replace("use std::cell::RefCell;", "use core::cell::RefCell;")
            .replace("use std::rc::Rc;", "use alloc::rc::Rc;")
            .replace("use std::sync::Arc;", "use tishlang_runtime::Arc;");
        fs::write(build_dir.join("src").join("generated_native.rs"), gen)
            .map_err(|e| format!("Cannot write generated_native.rs: {}", e))?;
    }
    fs::write(build_dir.join("src").join("main.rs"), rust_main)
        .map_err(|e| format!("Cannot write main.rs: {}", e))?;

    // Pass the GBA linker/target rustflags via the RUSTFLAGS env (which REPLACES,
    // not joins, any `[target.*].rustflags` from config files). This matters when
    // the build dir sits inside a project that already has a `.cargo/config.toml`
    // with `-Tgba.ld` — cargo *joins* rustflags arrays across config files, so a
    // config-file approach would pass `-Tgba.ld` twice ("region already defined").
    // build-std still comes from the generated `[unstable]` config (not rustflags).
    //
    // TISH_GBA_TARGET_DIR (opt-in, explicit — deliberately NOT the ambient
    // CARGO_TARGET_DIR, which the desktop path scrubs for good reason): share ONE
    // cargo target dir across every example's ROM build. Each example otherwise
    // carries a full private dependency tree — measured at ~45 GB across the
    // tish-gba fleet, and it filled the disk mid-build once. An inherited
    // CARGO_TARGET_DIR meanwhile made cargo write where the ELF lookup below
    // never looked ("GBA ELF not found" on a SUCCESSFUL compile), so that env is
    // scrubbed here and only the explicit opt-in steers both paths together.
    let shared_target = std::env::var_os("TISH_GBA_TARGET_DIR").map(PathBuf::from);
    let target_root = shared_target
        .clone()
        .unwrap_or_else(|| build_dir.join("target"));
    let mut cargo = Command::new("cargo");
    cargo
        .arg("build")
        .arg("--release")
        .current_dir(&build_dir)
        .env_remove("CARGO_TARGET_DIR")
        .env(
            "RUSTFLAGS",
            "-Clink-arg=-Tgba.ld -Ctarget-cpu=arm7tdmi -Cforce-frame-pointers=yes",
        )
        .env("CARGO_TERM_COLOR", "always");
    if let Some(dir) = &shared_target {
        cargo.env("CARGO_TARGET_DIR", dir);
    }
    let status = cargo
        .status()
        .map_err(|e| format!("Failed to run cargo for GBA build: {}", e))?;
    if !status.success() {
        return Err(format!(
            "GBA cargo build failed (see output above). Build dir: {}",
            build_dir.display()
        ));
    }

    // ELF → .gba via agb-gbafix. Resolved from the SAME root the build wrote to.
    let elf = target_root
        .join("thumbv4t-none-eabi")
        .join("release")
        .join(&cargo_name);
    if !elf.exists() {
        return Err(format!("GBA ELF not found at {}", elf.display()));
    }
    let rom = if output_path.extension().is_some_and(|e| e == "gba") {
        output_path.to_path_buf()
    } else {
        output_path.with_extension("gba")
    };
    let gbafix = Command::new("agb-gbafix")
        .arg(&elf)
        .arg("-o")
        .arg(&rom)
        .status()
        .map_err(|e| {
            format!(
                "Failed to run agb-gbafix ({}). Install it with: cargo install agb-gbafix",
                e
            )
        })?;
    if !gbafix.success() {
        return Err("agb-gbafix failed to produce the ROM".to_string());
    }
    Ok(())
}

/// Find the toolchain channel the project pinned, searching `start` and its ancestors.
///
/// Mirrors rustup's own lookup: nearest ancestor wins, and both the TOML form and the legacy
/// one-line `rust-toolchain` file are accepted. Returns `None` when no pin exists anywhere above the
/// project, which is what keeps unpinned projects on plain `nightly`.
///
/// Deliberately a line scan rather than a TOML parse: this runs on every build, needs no new
/// dependency, and a pin is always a single `channel = "…"` line in practice. Comment lines are
/// skipped so prose mentioning a channel cannot be mistaken for the pin.
fn find_project_toolchain_channel(start: &Path) -> Option<String> {
    for dir in start.ancestors() {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let Ok(text) = fs::read_to_string(dir.join(name)) else {
                continue;
            };
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('#') {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("channel") {
                    if let Some(value) = rest.trim_start().strip_prefix('=') {
                        let value = value.trim().trim_matches('"').trim_matches('\'');
                        if !value.is_empty() {
                            return Some(value.to_string());
                        }
                    }
                }
            }
            // Legacy form: the entire file is the toolchain name (no table, no assignment).
            let bare = text.trim();
            if !bare.is_empty() && !bare.contains('[') && !bare.contains('=') {
                return Some(bare.to_string());
            }
        }
    }
    None
}

/// `TISH_NATIVE_TARGET_DIR` — opt-in shared cargo target dir for native (desktop) builds.
///
/// Native builds compile the generated crate under a per-process temp dir that is deleted on
/// success (`cleanup_build_dir`), so nothing survives between two `tish build --target native`
/// invocations and CI recompiles every dependency each run. Inside the tish workspace the
/// workspace `target/` is shared automatically; a released compiler has no workspace, and this
/// env var is the equivalent for it: point it at a directory that persists (a CI cache) and
/// cargo reuses the dependency artifacts across builds. Deliberately NOT the ambient
/// `CARGO_TARGET_DIR` — see the GBA path for why that is scrubbed (`TISH_GBA_TARGET_DIR` is the
/// same opt-in for ROM builds). The directory is created if missing.
/// Where Cargo builds a native program: `TISH_NATIVE_TARGET_DIR` when set, else `target/tish-native/` in the
/// Tish checkout the runtime comes from — shared by every build, so the runtime is compiled once and reused.
/// Never the checkout's own `target/`: Cargo names the binary after `-o`, so `-o tish` would have replaced the
/// compiler in `target/release/` and `-o sh` shadowed the system shell for anything with it on `PATH`.
/// An installed compiler (npm/brew) ships no `target/`, so it uses the user cache dir instead (#802) — without
/// it every build compiled the whole dependency tree from scratch in its per-process temp dir.
fn native_target_dir(runtime_path: &str) -> Option<PathBuf> {
    if let Some(dir) = shared_native_target_dir() {
        return Some(dir);
    }
    let workspace_target = Path::new(runtime_path).parent()?.parent()?.join("target");
    if workspace_target.exists() {
        return Some(workspace_target.join("tish-native"));
    }
    let dir = user_cache_dir()?.join("tish").join("native-target");
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// The platform's per-user cache directory (`$XDG_CACHE_HOME`, `~/Library/Caches`, `%LOCALAPPDATA%`).
fn user_cache_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        return env("LOCALAPPDATA");
    }
    if let Some(dir) = env("XDG_CACHE_HOME") {
        return Some(dir);
    }
    let home = env("HOME")?;
    Some(if cfg!(target_os = "macos") { home.join("Library/Caches") } else { home.join(".cache") })
}

fn shared_native_target_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("TISH_NATIVE_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())?;
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!(
            "warning: TISH_NATIVE_TARGET_DIR={} is not usable ({e}); building in the temp dir",
            dir.display()
        );
        return None;
    }
    Some(dir)
}

/// Remove a finished build's per-PID source directory (#384). Called only on SUCCESS, after the
/// binary is copied out — the dir is then disposable (it holds only the generated crate source;
/// compiled artifacts live in the shared workspace `target/`). Left in place on any earlier error so a
/// failed build can be inspected, and preserved entirely when `TISH_KEEP_BUILD_DIR=1` (e.g. to read the
/// generated `main.rs`). Best-effort: a failed removal is ignored.
pub(crate) fn cleanup_build_dir(build_dir: &Path) {
    if std::env::var("TISH_KEEP_BUILD_DIR").as_deref() == Ok("1") {
        return;
    }
    let _ = std::fs::remove_dir_all(build_dir);
}

/// Build several native binaries in **one** nested Cargo project (shared `tishlang_runtime` compile).
///
/// `bins` order must match `outputs`: each `(stem, rust_code, generated_native_rs)` pairs with
/// `outputs[i].0` (entry path — used only for validation) and `outputs[i].1` (final binary path).
#[allow(clippy::too_many_arguments)] // orthogonal batch-build inputs (bins/outputs/modules/flags)
pub(crate) fn build_many_via_cargo(
    bins: Vec<(String, String, Option<String>)>,
    native_modules: Vec<ResolvedNativeModule>,
    features: &[String],
    extra_dependencies_toml: &str,
    needs_tokio: bool,
    needs_ui: bool,
    outputs: &[(&Path, &Path)],
    project_root: Option<&Path>,
) -> Result<(), String> {
    if bins.len() != outputs.len() {
        return Err(format!(
            "build_many_via_cargo: bins ({}) != outputs ({})",
            bins.len(),
            outputs.len()
        ));
    }
    for (i, (stem, _, _)) in bins.iter().enumerate() {
        let entry = outputs[i].0;
        let expect = entry.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if expect != stem {
            return Err(format!(
                "build_many_via_cargo: stem mismatch at {}: {} vs {}",
                i, stem, expect
            ));
        }
    }

    let batch_id = format!("many_{}", std::process::id());
    let build_dir = tishlang_build_utils::create_build_dir("tish_build_many", &batch_id)?;

    let runtime_path = tishlang_build_utils::find_runtime_path_for_project(project_root)?;

    let runtime_features = runtime_features_for_cargo(features);
    let runtime_refs: Vec<&str> = runtime_features.iter().map(String::as_str).collect();
    let features_str = if runtime_refs.is_empty() {
        String::new()
    } else {
        format!(", features = {:?}", runtime_refs)
    };

    let tokio_dep = if needs_tokio {
        "\ntokio = { version = \"1\", features = [\"rt-multi-thread\", \"macros\"] }\n"
    } else {
        ""
    };

    let native_deps: String = native_modules
        .iter()
        .filter(|m| m.use_path_dependency)
        .map(|m| {
            let path = m.crate_path.display().to_string().replace('\\', "/");
            format!("{} = {{ path = {:?} }}\n", m.package_name, path)
        })
        .collect();

    let mut more_deps = String::new();
    more_deps.push_str(tokio_dep);
    if !native_deps.is_empty() {
        more_deps.push_str(&format!("\n{}", native_deps));
    }
    if !extra_dependencies_toml.trim().is_empty() {
        more_deps.push_str(&format!("\n{}", extra_dependencies_toml));
    }
    // mimalloc global allocator for every binary in the batch (all are executables, always native here).
    let use_fast_alloc = fast_alloc_enabled();
    if use_fast_alloc {
        more_deps.push_str("\nmimalloc = \"0.1\"\n");
    }

    let ui_dep = if needs_ui {
        ui_dep_toml(&runtime_path, "tishlang_ui")
    } else {
        String::new()
    };

    let mut bin_tables = String::new();
    for (stem, rust_code, generated_native_rs) in &bins {
        let bin_dir = build_dir.join("src/bin").join(stem);
        fs::create_dir_all(&bin_dir).map_err(|e| format!("create bin dir: {}", e))?;

        let rust_main = if generated_native_rs.is_some() {
            inject_generated_native_mod(rust_code)
        } else {
            rust_code.clone()
        };
        let rust_main = if use_fast_alloc {
            inject_global_allocator(&rust_main)
        } else {
            rust_main
        };

        fs::write(bin_dir.join("main.rs"), rust_main)
            .map_err(|e| format!("write main.rs for {}: {}", stem, e))?;
        if let Some(gen) = generated_native_rs {
            fs::write(bin_dir.join("generated_native.rs"), gen)
                .map_err(|e| format!("write generated_native.rs for {}: {}", stem, e))?;
        }

        bin_tables.push_str(&format!(
            r#"[[bin]]
name = "{stem}"
path = "src/bin/{stem}/main.rs"

"#
        ));
    }

    let profile = nested_release_profile_toml();
    let cargo_toml = format!(
        r#"[package]
name = "tish_output_many"
version = "0.1.0"
edition = "2021"

{}{}
[dependencies]
{}
{}{}{}"#,
        bin_tables,
        profile,
        runtime_dep_toml(&runtime_path, &features_str),
        more_deps,
        ui_dep,
        if released_compiler_version().is_some() {
            String::new()
        } else {
            tishlang_patch_section(&runtime_path, &more_deps)
        }
    );

    fs::write(build_dir.join("Cargo.toml"), cargo_toml)
        .map_err(|e| format!("Cannot write Cargo.toml: {}", e))?;

    let target_dir = native_target_dir(&runtime_path);
    let binary_dir = target_dir
        .as_ref()
        .map(|t| t.join("release"))
        .unwrap_or_else(|| build_dir.join("target").join("release"));

    tishlang_build_utils::run_cargo_build(&build_dir, target_dir.as_deref(), None)?;

    for i in 0..bins.len() {
        let stem = bins[i].0.as_str();
        let output_path = outputs[i].1;
        let binary = tishlang_build_utils::find_release_binary(binary_dir.as_path(), stem)?;
        let target = tishlang_build_utils::resolve_output_path(output_path, stem);
        tishlang_build_utils::copy_binary_to_output(&binary, &target)?;
    }

    cleanup_build_dir(&build_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::nested_release_profile_toml;
    use super::runtime_features_for_cargo;

    /// The generated ROM crate must inherit the project's pin, or GBA builds float against whatever
    /// nightly the machine last downloaded (see `find_project_toolchain_channel`).
    #[test]
    fn project_toolchain_channel_is_inherited_from_nearest_pin() {
        use super::find_project_toolchain_channel;
        use std::fs;
        use std::path::PathBuf;
        // Scratch under the workspace target/ (never /tmp), unique per case.
        let base: PathBuf =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp_toolchain_test");
        let nested = base.join("examples").join("game");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&nested).unwrap();

        // No pin anywhere below the workspace: caller falls back to plain `nightly`.
        assert_eq!(find_project_toolchain_channel(&nested), None);

        // A pin several levels up is found, and prose in comments is not mistaken for it.
        fs::write(
            base.join("rust-toolchain.toml"),
            "# do not use a bare channel = \"nightly\"\n[toolchain]\nchannel = \"nightly-2026-07-22\"\ncomponents = [\"rust-src\"]\n",
        )
        .unwrap();
        assert_eq!(
            find_project_toolchain_channel(&nested).as_deref(),
            Some("nightly-2026-07-22")
        );

        // Nearest ancestor wins, matching rustup's own lookup.
        fs::write(nested.join("rust-toolchain"), "nightly-2026-01-01\n").unwrap();
        assert_eq!(
            find_project_toolchain_channel(&nested).as_deref(),
            Some("nightly-2026-01-01")
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// `TISH_NATIVE_THIN_LTO=1` selects thin LTO for native release builds; fast wins over it.
    #[test]
    fn native_release_profile_follows_env() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("TISH_FAST_NATIVE_BUILD");
        std::env::remove_var("TISH_NATIVE_THIN_LTO");
        assert!(nested_release_profile_toml().contains("lto = \"fat\""));
        std::env::set_var("TISH_NATIVE_THIN_LTO", "1");
        let thin = nested_release_profile_toml();
        assert!(thin.contains("lto = \"thin\"") && thin.contains("codegen-units = 8"));
        std::env::set_var("TISH_FAST_NATIVE_BUILD", "1");
        assert!(
            nested_release_profile_toml().contains("lto = \"off\""),
            "fast wins over thin"
        );
        std::env::remove_var("TISH_FAST_NATIVE_BUILD");
        std::env::remove_var("TISH_NATIVE_THIN_LTO");
    }

    /// `TISH_NATIVE_TARGET_DIR`: unset/empty → None (temp-dir build); set → that dir, created.
    #[test]
    fn shared_native_target_dir_follows_env() {
        use super::shared_native_target_dir;
        use std::fs;
        use std::path::PathBuf;
        // Only this test touches TISH_NATIVE_TARGET_DIR; the lock keeps it single-threaded anyway.
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("TISH_NATIVE_TARGET_DIR");
        assert!(shared_native_target_dir().is_none());
        std::env::set_var("TISH_NATIVE_TARGET_DIR", "");
        assert!(shared_native_target_dir().is_none());
        // Scratch under the workspace target/ (never /tmp), unique per case.
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp_shared_target_test")
            .join(format!("t_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("TISH_NATIVE_TARGET_DIR", &dir);
        let got = shared_native_target_dir().expect("set → Some");
        assert_eq!(got, dir);
        assert!(dir.is_dir(), "the shared target dir is created on demand");
        std::env::remove_var("TISH_NATIVE_TARGET_DIR");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    /// #384: `cleanup_build_dir` removes a finished build's dir by default, and preserves it under
    /// `TISH_KEEP_BUILD_DIR=1`.
    #[test]
    fn cleanup_build_dir_removes_by_default_and_keeps_on_flag() {
        use std::path::PathBuf;
        // Scratch under the workspace target/ (never /tmp), unique per case.
        let base: PathBuf =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp_cleanup_test");
        let removed = base.join("to_remove");
        let kept = base.join("to_keep");
        for d in [&removed, &kept] {
            std::fs::create_dir_all(d.join("src")).unwrap();
            std::fs::write(d.join("src/main.rs"), "fn main(){}").unwrap();
        }

        std::env::remove_var("TISH_KEEP_BUILD_DIR");
        super::cleanup_build_dir(&removed);
        assert!(!removed.exists(), "default should remove the build dir");

        std::env::set_var("TISH_KEEP_BUILD_DIR", "1");
        super::cleanup_build_dir(&kept);
        assert!(
            kept.exists(),
            "TISH_KEEP_BUILD_DIR=1 should preserve the build dir"
        );
        std::env::remove_var("TISH_KEEP_BUILD_DIR");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn runtime_features_full_expands() {
        let f = runtime_features_for_cargo(&["full".to_string()]);
        assert!(f.contains(&"http".to_string()));
        assert!(f.contains(&"fs".to_string()));
        assert!(f.contains(&"process".to_string()));
        assert!(f.contains(&"regex".to_string()));
        assert!(f.contains(&"ws".to_string()));
    }

    #[test]
    fn runtime_features_merges_full_and_specific() {
        let f = runtime_features_for_cargo(&["full".to_string(), "http".to_string()]);
        // `full` expands to every RUNTIME_CARGO_FEATURES entry; redundant `http` must not duplicate.
        assert_eq!(f.len(), super::RUNTIME_CARGO_FEATURES.len());
        assert_eq!(f.iter().filter(|x| *x == "http").count(), 1);
    }

    // #581 — the GBA ROM profile policy. The default used to be fat LTO + 1 CGU, so every
    // `tish build --target gba` paid a full fat-LTO link over the ~20k-line `run()` a real game
    // generates. These assert the policy rather than the wall-clock (which is machine-dependent):
    // thin by default, fat still reachable, and a genuinely fast iteration profile.
    //
    // Serialized because they mutate process-wide env; `gba_cargo_profiles_toml` reads it directly.
    #[test]
    fn gba_profiles_follow_581_policy() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let restore = |k: &str, v: Option<String>| match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        };
        let keys = [
            "TISH_GBA_FAT_LTO",
            "TISH_GBA_THIN_LTO",
            "TISH_FAST_NATIVE_BUILD",
            "TISH_GBA_DEBUG",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        for k in keys {
            std::env::remove_var(k);
        }

        // ⚠️ FAT IS THE DEFAULT, AND THE CONSTRAINT IS STACK, NOT LINK TIME. #581 briefly made thin
        // the default; it costs ~3.4 KB of stack frame on a real ROM (measured on tish-gba's
        // examples/ffta: 31,056 B combined under fat vs 34,504 under thin, against 32,512 usable),
        // and the overflow does not trap — it aliases into EWRAM through the GBA's 256 KB mirror and
        // corrupts the heap silently. See docs/gba-target.md.
        let default = super::gba_cargo_profiles_toml();
        assert!(
            default.contains(r#"lto = "fat""#) && default.contains("codegen-units = 1"),
            "default ROM profile must be fat LTO + 1 CGU — smallest stack frames:\n{default}"
        );
        assert!(
            !default.contains(r#"lto = "thin""#),
            "thin LTO must be opt-in via TISH_GBA_THIN_LTO, not the default:\n{default}"
        );
        assert!(
            default.contains("debug = false"),
            "release debuginfo must be opt-in via TISH_GBA_DEBUG (#581)"
        );

        // Legacy: scripts that set TISH_GBA_FAT_LTO=1 still get fat (now a no-op, not an error).
        std::env::set_var("TISH_GBA_FAT_LTO", "1");
        let ship = super::gba_cargo_profiles_toml();
        assert!(
            ship.contains(r#"lto = "fat""#) && ship.contains("codegen-units = 1"),
            "TISH_GBA_FAT_LTO=1 must keep working as a no-op:\n{ship}"
        );
        std::env::remove_var("TISH_GBA_FAT_LTO");

        // The opt-in that #581 was really about: faster iteration where stack headroom allows.
        std::env::set_var("TISH_GBA_THIN_LTO", "1");
        let thin = super::gba_cargo_profiles_toml();
        assert!(
            thin.contains(r#"lto = "thin""#) && thin.contains("codegen-units = 8"),
            "TISH_GBA_THIN_LTO=1 must select thin LTO across 8 CGUs:\n{thin}"
        );
        std::env::remove_var("TISH_GBA_THIN_LTO");

        std::env::set_var("TISH_FAST_NATIVE_BUILD", "1");
        let fast = super::gba_cargo_profiles_toml();
        assert!(
            fast.contains("lto = \"off\"") && fast.contains("opt-level = 1"),
            "TISH_FAST_NATIVE_BUILD=1 is the iteration profile — no LTO, opt-level 1 (#581):\n{fast}"
        );
        std::env::remove_var("TISH_FAST_NATIVE_BUILD");

        std::env::set_var("TISH_GBA_DEBUG", "1");
        assert!(
            super::gba_cargo_profiles_toml().contains("debug = true"),
            "TISH_GBA_DEBUG=1 must keep release debuginfo (#581)"
        );

        for (k, v) in saved {
            restore(k, v);
        }
    }
}
