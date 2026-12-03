//! Tish CLI - run, REPL, build to native or other targets.

// Fast allocator for the whole process. tish's object/array/string workloads are allocation-bound
// (sampling profiles spend a large fraction in system malloc/free + Arc drops); mimalloc is much
// faster for the many-small-allocations pattern — the technique JSC uses with bmalloc. Transparent:
// it only changes WHICH malloc backs every allocation, never program behaviour. `fast-alloc` is in
// `default`; `--no-default-features` falls back to the system allocator.
#[cfg(feature = "fast-alloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod cargo_native_registry;
mod cli_help;
mod repl_completion;

use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use tishlang_core::VmRef;

use clap::FromArgMatches;
use rustyline::{Behavior, ColorMode, CompletionType, Config, Editor};

use cli_help::{Cli, Commands, CompileModuleArgs};

/// Normalize `--feature` / `--feature http,timers,fs` / `--feature full` for VM runs and native builds.
fn normalize_capability_flags(features: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for s in features {
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if part == "full" {
                for name in ["http", "timers", "fs", "process", "regex", "ws", "tty", "ffi"] {
                    out.insert(name.to_string());
                }
            } else {
                out.insert(part.to_string());
            }
        }
    }
    out
}

/// VM capabilities for `run` / `repl` / stdin with the bytecode VM.
///
/// If the user passes no `--feature`, enable **everything linked into this `tish` binary**
/// (so `cargo run --bin tish --features full -- script.tish` does not need `--feature full`).
/// If they pass `--feature …`, use **only** that set (e.g. restrict a full build to `http` only).
fn vm_capabilities_for_cli_run(cli_features: &[String]) -> HashSet<String> {
    if cli_features.is_empty() {
        tishlang_vm::all_compiled_capabilities()
    } else {
        normalize_capability_flags(cli_features)
    }
}

/// `--feature` list for `tish build --target native`: same default as `tish run` (all linked-in caps).
fn native_build_features_from_cli(cli_features: &[String]) -> Vec<String> {
    let mut v: Vec<String> = if cli_features.is_empty() {
        tishlang_vm::all_compiled_capabilities()
            .into_iter()
            .collect()
    } else {
        // Normalize exactly like `tish run`: split comma-separated values (`--feature http,timers`)
        // and expand `full`. Without this, a value like "http,timers,process" was treated as one
        // opaque feature name, so `has_feature("http")` was false and the http runtime imports were
        // never emitted — async `fetch` then failed to compile (issue #209).
        normalize_capability_flags(cli_features)
            .into_iter()
            .collect()
    };
    v.sort();
    v
}

/// `tish script.tish` → insert `run` so it matches `tish run script.tish` (npx / npm UX).
fn argv_with_implicit_run(mut argv: Vec<String>) -> Vec<String> {
    if argv.len() >= 2 {
        let first = argv[1].as_str();
        const SUBCOMMANDS: &[&str] = &[
            "run",
            "repl",
            "test",
            "build",
            "compile-module",
            "resolve-id",
            "dump-ast",
        ];
        let looks_like_file = !first.starts_with('-') && !SUBCOMMANDS.contains(&first);
        if looks_like_file {
            argv.insert(1, "run".to_string());
        }
    }
    argv
}

fn main() {
    let no_opt_env = std::env::var_os("TISH_NO_OPTIMIZE")
        .map(|v| v == "1" || v == "true" || v == "yes")
        .unwrap_or(false);

    // `tish -` (like `node -` / `bun -`); clap would treat `-` as an invalid subcommand.
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() == 2 && argv[1] == "-" {
        let result = run_stdin_pipe("vm", &[], no_opt_env, true);
        if let Err(e) = result {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
        return;
    }

    if cli_help::argv_requests_help(&argv) {
        cli_help::print_banner_with_help(&argv);
        std::process::exit(0);
    }

    let argv = argv_with_implicit_run(argv);
    let matches = cli_help::build_command().get_matches_from(&argv);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let result = match cli.command {
        Some(Commands::Run(a)) => {
            // Expose a node-shaped `process.argv` to the script: `[tish-exe, <file>, args...]`,
            // so `tish run main.tish a b` gives the script `["…/tish", "main.tish", "a", "b"]`
            // (not the `run` subcommand). Interp/VM read this via `tishlang_core::process_argv`. #88
            let exe = std::env::args()
                .next()
                .unwrap_or_else(|| "tish".to_string());
            let mut argv = Vec::with_capacity(a.script_args.len() + 2);
            argv.push(exe);
            argv.push(a.file.clone());
            argv.extend(a.script_args.iter().cloned());
            tishlang_core::set_process_argv(argv);
            run_file(
                &a.file,
                &a.backend,
                &a.features,
                a.no_optimize || no_opt_env,
            )
        }
        Some(Commands::Test(a)) => {
            #[cfg(feature = "test-runner")]
            {
                use tishlang_test::report::ReporterKind;
                use tishlang_test::{run_tests, TestOptions};

                let reporter = match a.reporter.as_str() {
                    "dots" => ReporterKind::Dots,
                    _ => ReporterKind::Console,
                };
                let (roots, filters) = if a.filters.is_empty() {
                    (vec![std::path::PathBuf::from(".")], Vec::new())
                } else {
                    // Path-like args that exist become discovery roots; others are substring filters.
                    let mut roots = Vec::new();
                    let mut filters = Vec::new();
                    for f in &a.filters {
                        let p = std::path::PathBuf::from(f);
                        if p.exists() {
                            roots.push(p);
                        } else {
                            filters.push(f.clone());
                        }
                    }
                    if roots.is_empty() {
                        roots.push(std::path::PathBuf::from("."));
                    }
                    (roots, filters)
                };
                let shard = a.shard.as_ref().and_then(|s| {
                    let parts: Vec<_> = s.split('/').collect();
                    if parts.len() == 2 {
                        let i = parts[0].parse().ok()?;
                        let n = parts[1].parse().ok()?;
                        Some((i, n))
                    } else {
                        None
                    }
                });
                let backend = a.backend.as_str();
                if backend != "vm" {
                    // The interpreter cannot host test callbacks: its closures are bound to the
                    // `Evaluator`, which is dropped before the collected suite runs. `--backend
                    // interp` used to be accepted and then fail on the simplest test file.
                    let hint = if backend == "interp" {
                        "`--backend interp` cannot run tests: interpreter closures are bound to the evaluator and cannot be called back after collection"
                    } else {
                        "`--backend native` is not implemented yet"
                    };
                    eprintln!(
                        "error: unsupported --backend `{backend}` for tish test (use `vm`); {hint}"
                    );
                    std::process::exit(2);
                }
                let opts = TestOptions {
                    roots,
                    filters,
                    name_pattern: a.test_name_pattern.clone(),
                    timeout_ms: a.timeout,
                    bail: a.bail,
                    retry: a.retry,
                    update_snapshots: a.update_snapshots,
                    reporter,
                    junit_path: a.reporter_outfile.as_ref().map(std::path::PathBuf::from),
                    only: a.only,
                    backend: a.backend.clone(),
                    no_optimize: a.no_optimize || no_opt_env,
                    features: a.features.clone(),
                    shard,
                    randomize: a.randomize || a.seed.is_some(),
                    seed: a.seed,
                    rerun_each: a.rerun_each,
                    tags: a.tags.clone(),
                    preload: a.preload.iter().map(std::path::PathBuf::from).collect(),
                    ci: a.ci,
                    coverage: a.coverage || a.coverage_dir.is_some(),
                    coverage_dir: a.coverage_dir.as_ref().map(std::path::PathBuf::from),
                };
                if a.watch {
                    let code = tishlang_test::run_tests_watch(opts);
                    std::process::exit(code);
                }
                let result = run_tests(opts);
                std::process::exit(result.exit_code);
            }
            #[cfg(not(feature = "test-runner"))]
            {
                let _ = a;
                Err(
                    "tish test requires the test-runner feature (included in --features full)"
                        .into(),
                )
            }
        }
        Some(Commands::Repl(a)) => run_repl(&a.backend, a.no_optimize || no_opt_env, &a.features),
        Some(Commands::Build(a)) => {
            // `--check warn|error` drives the gradual type checker via the same channel as the
            // `TISH_CHECK` env var that `tishlang_compile::run_type_check` reads.
            if let Some(mode) = &a.check {
                std::env::set_var("TISH_CHECK", mode);
            }
            if let Err(e) =
                tishlang_compile::apply_resolve_env(a.platform.as_deref(), a.surface.as_deref())
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            build_file(
                &a.file,
                &a.output,
                &a.target,
                &a.native_backend,
                &a.features,
                a.no_optimize || no_opt_env,
                a.source_map,
                a.ios_triple.as_deref(),
                &a.crate_type,
                &a.format,
                &a.jsx_import_source,
                a.types,
            )
        }
        Some(Commands::CompileModule(a)) => {
            if let Err(e) =
                tishlang_compile::apply_resolve_env(a.platform.as_deref(), a.surface.as_deref())
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            compile_module(&a)
        }
        Some(Commands::ResolveId {
            source,
            importer,
            platform,
            surface,
        }) => tishlang_compile::resolve_id_public(
            &source,
            importer.as_deref(),
            platform.as_deref(),
            surface.as_deref(),
        )
        .map(|path| {
            println!("{path}");
        }),
        Some(Commands::DumpAst {
            file,
            ignore_indent,
        }) => dump_ast(&file, ignore_indent),
        None => {
            if io::stdin().is_terminal() {
                run_repl("vm", no_opt_env, &[])
            } else {
                // `echo '...' | tish` — run script from stdin (Bun-style)
                run_stdin_pipe("vm", &[], no_opt_env, false)
            }
        }
    };

    if let Err(e) = result {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

/// Read stdin and run as Tish. If `fail_on_empty`, `tish run -` / `tish -` get an error; if false, empty stdin exits 0.
fn run_stdin_pipe(
    backend: &str,
    features: &[String],
    no_optimize: bool,
    fail_on_empty: bool,
) -> Result<(), String> {
    // `tish -` / piped stdin: the script is "-", like `node -` (no-op if `tish run -` set it already).
    let exe = tishlang_core::process_argv()
        .into_iter()
        .next()
        .unwrap_or_else(|| "tish".to_string());
    tishlang_core::set_process_argv(vec![exe, "-".to_string()]);
    let mut source = String::new();
    io::stdin()
        .read_to_string(&mut source)
        .map_err(|e| format!("Cannot read stdin: {}", e))?;
    if source.trim().is_empty() {
        if fail_on_empty {
            return Err(
                "No source on stdin. Example: echo 'console.log(1)' | tish   or   tish run -"
                    .into(),
            );
        }
        return Ok(());
    }
    run_stdin_source(&source, backend, features, no_optimize)
}

fn run_stdin_source(
    source: &str,
    backend: &str,
    features: &[String],
    no_optimize: bool,
) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let modules = tishlang_compile::resolve_project_from_stdin(source, &cwd)?;
    tishlang_compile::detect_cycles(&modules)?;
    let prog = tishlang_compile::merge_modules(modules)?.program;
    let program = if no_optimize {
        prog
    } else {
        tishlang_opt::optimize(&prog)
    };
    run_program(&program, &cwd, backend, no_optimize, features, None)
}

fn run_file(
    path: &str,
    backend: &str,
    features: &[String],
    no_optimize: bool,
) -> Result<(), String> {
    let program = if path == "-" {
        return run_stdin_pipe(backend, features, no_optimize, true);
    } else {
        let path = Path::new(path)
            .canonicalize()
            .map_err(|e| format!("Cannot resolve {}: {}", path, e))?;
        let project_root = path.parent().and_then(|p| {
            if p.file_name().and_then(|n| n.to_str()) == Some("src") {
                p.parent()
            } else {
                Some(p)
            }
        });

        if path.extension().map(|e| e == "js") == Some(true) {
            let prog = tishlang_js_to_tish::convert(
                &fs::read_to_string(&path).map_err(|e| format!("{}", e))?,
            )
            .map_err(|e| format!("{}", e))?;
            if no_optimize {
                prog
            } else {
                tishlang_opt::optimize(&prog)
            }
        } else {
            let modules = tishlang_compile::resolve_project(&path, project_root)?;
            tishlang_compile::detect_cycles(&modules)?;
            let prog = tishlang_compile::merge_modules(modules)?.program;
            if no_optimize {
                prog
            } else {
                tishlang_opt::optimize(&prog)
            }
        }
    };

    let ffi_base = Path::new(path)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    run_program(
        &program,
        &ffi_base,
        backend,
        no_optimize,
        features,
        Some(path),
    )
}

/// Load every `ffi:<path>` cdylib the program imports, resolving each path relative to `base_dir`
/// (the importing file's directory). Returns `(spec, exports)` pairs the backends register as
/// native modules so `import { f } from "ffi:./lib.dylib"` resolves to the extension's exports.
fn load_ffi_modules(
    program: &tishlang_ast::Program,
    base_dir: &Path,
) -> Result<Vec<(String, tishlang_core::ObjectMap)>, String> {
    let mut out = Vec::new();
    // `ffi_native_specs` yields each spec once (deduplicated in first-seen order); distinct
    // spellings of the same library collapse inside `load_module`'s resolved-path cache (#711).
    for spec in tishlang_compile::ffi_native_specs(program) {
        let rel = spec.strip_prefix("ffi:").unwrap_or(spec.as_str());
        let lib_path = base_dir.join(rel);
        let path_str = lib_path
            .to_str()
            .ok_or_else(|| format!("ffi: non-UTF-8 path: {}", lib_path.display()))?;
        let exports = tishlang_ffi::load_module(path_str)?;
        out.push((spec, exports));
    }
    Ok(out)
}

fn run_program(
    program: &tishlang_ast::Program,
    base_dir: &Path,
    backend: &str,
    no_optimize: bool,
    features: &[String],
    source_name: Option<&str>,
) -> Result<(), String> {
    // FFI: load each `ffi:<path>` cdylib (resolved relative to the importing file) into a
    // name→export map the backends register as a native module. Built once, shared across backends.
    let ffi_modules = load_ffi_modules(program, base_dir)?;

    if backend == "interp" {
        if !ffi_modules.is_empty() {
            // The interpreter runs on `EvalValue`, but the FFI shim is built over core `Value`;
            // bridging the two is a follow-up. `ffi:` works on the default VM backend today.
            return Err(
                "ffi: native extensions currently require the default (VM) backend; \
                 run without `--backend interp`"
                    .to_string(),
            );
        }
        let mut eval = tishlang_eval::Evaluator::new();
        if !features.is_empty() {
            eval.set_capabilities(vm_capabilities_for_cli_run(features));
        }
        let value = eval.eval_program(program)?;
        #[cfg(feature = "timers")]
        {
            let _ = eval.run_timer_phase();
        }
        if !matches!(value, tishlang_eval::Value::Null) {
            println!(
                "{}",
                tishlang_eval::format_value_for_console(
                    &value,
                    tishlang_core::use_console_colors()
                )
            );
        }
        return Ok(());
    }

    let source_arc: Option<std::sync::Arc<str>> = source_name.map(std::sync::Arc::from);
    let chunk = if no_optimize {
        // `--no-optimize` keeps the simpler path; line info is most useful with optimization on.
        let mut c = tishlang_bytecode::compile_unoptimized(program).map_err(|e| e.to_string())?;
        c.source = source_arc.clone();
        c
    } else {
        tishlang_bytecode::compile_with_source(program, source_arc.clone())
            .map_err(|e| e.to_string())?
    };
    let caps = vm_capabilities_for_cli_run(features);
    let mut vm = tishlang_vm::Vm::with_capabilities(caps);
    cargo_native_registry::register_bytecode_native_modules(&mut vm);
    for (spec, exports) in ffi_modules {
        vm.register_native_module(spec, exports);
    }
    let value = vm.run_with_options(&chunk, false)?;
    vm.run_pending_timers();
    if !matches!(value, tishlang_core::Value::Null) {
        println!(
            "{}",
            tishlang_core::format_value_styled(&value, tishlang_core::use_console_colors())
        );
    }
    Ok(())
}

fn run_repl(backend: &str, no_optimize: bool, features: &[String]) -> Result<(), String> {
    cli_help::print_tish_banner();
    println!("Tish REPL (Ctrl-D to exit)");
    let mut buffer = String::new();

    if backend == "interp" {
        let mut eval = tishlang_eval::Evaluator::new();
        let mut multiline = String::new();
        loop {
            let prompt = repl_prompt(multiline.is_empty());
            print!("{}", prompt);
            io::stdout().flush().map_err(|e| e.to_string())?;
            buffer.clear();
            if io::stdin()
                .read_line(&mut buffer)
                .map_err(|e| e.to_string())?
                == 0
            {
                if !multiline.is_empty() {
                    let _ = tishlang_parser::parse(multiline.trim());
                }
                break;
            }
            let line = buffer.trim_end();
            if multiline.is_empty() && line.is_empty() {
                continue;
            }
            if multiline.is_empty() {
                multiline = line.to_string();
            } else {
                multiline.push('\n');
                multiline.push_str(line);
            }
            match tishlang_parser::parse(multiline.trim()) {
                Ok(program) => {
                    match eval.eval_program(&program) {
                        Ok(v) => {
                            #[cfg(feature = "timers")]
                            {
                                let _ = eval.run_timer_phase();
                            }
                            if !matches!(v, tishlang_eval::Value::Null) {
                                println!(
                                    "{}",
                                    tishlang_eval::format_value_for_console(
                                        &v,
                                        tishlang_core::use_console_colors()
                                    )
                                );
                            }
                        }
                        Err(e) => eprintln!("{}", e),
                    }
                    multiline.clear();
                }
                Err(e) => {
                    if e.to_lowercase().contains("eof") {
                        // Incomplete: keep reading
                    } else {
                        eprintln!("Parse error: {}", e);
                        multiline.clear();
                    }
                }
            }
        }
        return Ok(());
    }

    // VM backend with tab completion (e.g. a. -> properties/methods)
    if !std::io::stdin().is_terminal() {
        eprintln!("Note: Tab completion and grey preview require an interactive terminal (TTY).");
    }
    let mut vm0 = tishlang_vm::Vm::with_capabilities(vm_capabilities_for_cli_run(features));
    cargo_native_registry::register_bytecode_native_modules(&mut vm0);
    let vm = VmRef::new(vm0);
    let completer = repl_completion::ReplCompleter {
        vm: vm.clone(),
        no_optimize,
    };
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .color_mode(ColorMode::Forced)
        .behavior(Behavior::PreferTerm)
        .build();
    let mut rl: Editor<repl_completion::ReplCompleter, _> =
        Editor::with_config(config).map_err(|e| e.to_string())?;
    rl.set_helper(Some(completer));

    if let Some(ref path) = tish_history_path() {
        let _ = rl.load_history(path);
    }

    println!("Tab after 'obj.' for completions (grey preview); press Tab again for full list.");
    println!("Multi-line: type until the statement is complete; use ... continuation prompt.");

    let mut buffer = String::new();

    loop {
        let prompt = repl_prompt(buffer.is_empty());
        let line = match rl.readline(&prompt) {
            Ok(l) => l,
            Err(rustyline::error::ReadlineError::Eof) => {
                if buffer.is_empty() {
                    break;
                }
                match tishlang_parser::parse(buffer.trim()) {
                    Ok(program) => {
                        let compile_fn = if no_optimize {
                            tishlang_bytecode::compile_for_repl_unoptimized
                        } else {
                            tishlang_bytecode::compile_for_repl
                        };
                        if let Ok(chunk) = compile_fn(&program) {
                            let _ = vm.borrow_mut().run_with_options(&chunk, true);
                        }
                    }
                    Err(e) => eprintln!("Parse error: {}", e),
                }
                break;
            }
            Err(rustyline::error::ReadlineError::Interrupted) => {
                buffer.clear();
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let line = line.trim_end();
        if buffer.is_empty() && line.is_empty() {
            continue;
        }
        if buffer.is_empty() {
            buffer = line.to_string();
        } else {
            buffer.push('\n');
            buffer.push_str(line);
        }
        match tishlang_parser::parse(buffer.trim()) {
            Ok(program) => {
                let compile_fn = if no_optimize {
                    tishlang_bytecode::compile_for_repl_unoptimized
                } else {
                    tishlang_bytecode::compile_for_repl
                };
                match compile_fn(&program) {
                    Ok(chunk) => match vm.borrow_mut().run_with_options(&chunk, true) {
                        Ok(v) => {
                            if !matches!(v, tishlang_core::Value::Null) {
                                println!(
                                    "{}",
                                    tishlang_core::format_value_styled(
                                        &v,
                                        tishlang_core::use_console_colors()
                                    )
                                );
                            }
                        }
                        Err(e) => eprintln!("{}", e),
                    },
                    Err(e) => eprintln!("Compile error: {}", e),
                }
                let _ = rl.add_history_entry(buffer.trim());
                buffer.clear();
            }
            Err(e) => {
                if e.to_lowercase().contains("eof") {
                    // Incomplete: keep accumulating (Python-style ... prompt)
                } else {
                    eprintln!("Parse error: {}", e);
                    buffer.clear();
                }
            }
        }
    }

    if let Some(ref path) = tish_history_path() {
        let _ = rl.save_history(path);
    }
    Ok(())
}

/// REPL prompt with green caret when stdout is a TTY (platform-style).
fn repl_prompt(primary: bool) -> String {
    if tishlang_core::use_console_colors() {
        if primary {
            "\x1b[32m> \x1b[0m".to_string()
        } else {
            "\x1b[32m... \x1b[0m".to_string()
        }
    } else if primary {
        "> ".to_string()
    } else {
        "... ".to_string()
    }
}

/// Path to REPL history file (Python-style: ~/.tish_history).
fn tish_history_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    home.map(|h| PathBuf::from(h).join(".tish_history"))
}

fn compile_to_js(
    input_path: &Path,
    output_path: &str,
    optimize: bool,
    source_map: bool,
    format: &str,
    jsx_import_source: &str,
    types: bool,
) -> Result<(), String> {
    if format != "bundle" && format != "esm" {
        return Err(format!(
            "Unknown --format '{}' for --target js. Use 'bundle' (single merged file) or 'esm' (one file per module).",
            format
        ));
    }
    if source_map && optimize {
        return Err(
            "tish build --target js --source-map requires --no-optimize (mappings follow unmerged statement order)."
                .into(),
        );
    }
    if source_map
        && (input_path.extension().map(|e| e == "jsx") == Some(true)
            || input_path.extension().map(|e| e == "js") == Some(true))
    {
        return Err(
            "tish build --target js --source-map is only supported for .tish project builds (not single-file .jsx / .js inputs)."
                .into(),
        );
    }
    let project_root = input_path.parent().and_then(|p| {
        if p.file_name().and_then(|n| n.to_str()) == Some("src") {
            p.parent()
        } else {
            Some(p)
        }
    });
    if format == "esm" {
        return compile_to_js_esm(
            input_path,
            output_path,
            optimize,
            source_map,
            project_root,
            jsx_import_source,
            types,
        );
    }
    if types {
        return Err("tish build --types needs --format esm (declarations are written per module).".into());
    }
    let out_path = Path::new(output_path);
    let out_path = if out_path.extension().is_none()
        || out_path.extension() == Some(std::ffi::OsStr::new(""))
    {
        out_path.with_extension("js")
    } else {
        out_path.to_path_buf()
    };
    let out_js_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("out.js");

    let (js, map_json) = if input_path.extension().map(|e| e == "jsx") == Some(true) {
        let source = fs::read_to_string(input_path).map_err(|e| format!("{}", e))?;
        let wrapped = format!(
            "export fn __TishJsxRoot() {{\n  return (\n{}\n  )\n}}",
            source.trim()
        );
        let program =
            tishlang_parser::parse(&wrapped).map_err(|e| format!("JSX wrapper parse: {}", e))?;
        let p = if optimize {
            tishlang_opt::optimize(&program)
        } else {
            program
        };
        let js =
            tishlang_compile_js::compile_with_jsx(&p, optimize).map_err(|e| format!("{}", e))?;
        (js, None)
    } else if input_path.extension().map(|e| e == "js") == Some(true) {
        let source = fs::read_to_string(input_path).map_err(|e| format!("{}", e))?;
        let program = tishlang_js_to_tish::convert(&source).map_err(|e| format!("{}", e))?;
        let js = tishlang_compile_js::compile_with_jsx(&program, optimize)
            .map_err(|e| format!("{}", e))?;
        (js, None)
    } else if source_map {
        let bundle = tishlang_compile_js::compile_project_with_jsx_and_source_map(
            input_path,
            project_root,
            out_js_name,
        )
        .map_err(|e| format!("{}", e))?;
        (bundle.js, bundle.source_map_json)
    } else {
        let js = tishlang_compile_js::compile_project_with_jsx(input_path, project_root, optimize)
            .map_err(|e| format!("{}", e))?;
        (js, None)
    };

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create output directory {}: {}", parent.display(), e))?;
    }
    let mut js_out = js;
    if let Some(map) = &map_json {
        let map_path = out_path.with_extension("js.map");
        fs::write(&map_path, map)
            .map_err(|e| format!("Cannot write {}: {}", map_path.display(), e))?;
        let map_url = map_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("out.js.map");
        js_out.push_str(&format!("\n//# sourceMappingURL={map_url}\n"));
        println!("Built: {}", map_path.display());
    }
    fs::write(&out_path, js_out)
        .map_err(|e| format!("Cannot write {}: {}", out_path.display(), e))?;
    println!("Built: {}", out_path.display());
    Ok(())
}

/// `--target js --format esm`: emit one `.js` per `.tish` module under the output directory,
/// preserving the source tree layout, with real ES `import`/`export` so a bundler (Vite/Rollup)
/// can tree-shake and code-split. `-o` is treated as a directory.
fn compile_to_js_esm(
    input_path: &Path,
    output_path: &str,
    optimize: bool,
    source_map: bool,
    project_root: Option<&Path>,
    jsx_import_source: &str,
    types: bool,
) -> Result<(), String> {
    if source_map {
        return Err(
            "tish build --target js --format esm does not yet support --source-map; use --format bundle for source maps."
                .into(),
        );
    }
    if input_path.extension().map(|e| e == "jsx") == Some(true)
        || input_path.extension().map(|e| e == "js") == Some(true)
    {
        return Err(
            "tish build --target js --format esm is only supported for .tish entry files; use --format bundle for .jsx / .js inputs."
                .into(),
        );
    }
    let modules = tishlang_compile_js::compile_project_esm(
        input_path,
        project_root,
        optimize,
        jsx_import_source,
    )
    .map_err(|e| format!("{}", e))?;
    let out_dir = Path::new(output_path);
    fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "Cannot create output directory {}: {}",
            out_dir.display(),
            e
        )
    })?;
    for module in &modules {
        let out = out_dir.join(&module.relative_path);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Cannot create output directory {}: {}", parent.display(), e)
            })?;
        }
        fs::write(&out, &module.js)
            .map_err(|e| format!("Cannot write {}: {}", out.display(), e))?;
        if types {
            let dts = out.with_extension("d.ts");
            fs::write(&dts, &module.dts)
                .map_err(|e| format!("Cannot write {}: {}", dts.display(), e))?;
        }
    }
    println!("Built {} module(s) to {}", modules.len(), out_dir.display());
    // The entry may sit in a subtree (the output is rooted at the directory common to every module,
    // which can be an ancestor of the entry when deps live in sibling packages / node_modules), so
    // point the user at the actual entry `.js` they should hand to a bundler.
    let entry_js = input_path
        .canonicalize()
        .unwrap_or_else(|_| input_path.to_path_buf())
        .with_extension("js");
    if let Some(entry_rel) = modules
        .iter()
        .filter(|m| entry_js.ends_with(&m.relative_path))
        .max_by_key(|m| m.relative_path.components().count())
        .map(|m| m.relative_path.clone())
    {
        println!("Entry: {}", out_dir.join(entry_rel).display());
    }
    Ok(())
}

/// `tish compile-module FILE` (#284): compile a single `.tish` file to one ES module and print it
/// to stdout. This is the fast, in-graph path the Vite plugin shells out to in `load()` — only the
/// one file is read (no dependency graph resolution), so Vite owns the module graph and can HMR a
/// leaf module without a full reload.
///
/// With a source map (default), stdout is a JSON envelope `{"js":…,"map":…}` so the plugin gets
/// both artifacts from one spawn; with `--no-source-map`, stdout is raw ES module JS.
fn compile_module(args: &CompileModuleArgs) -> Result<(), String> {
    if args.target != "js" {
        return Err(format!(
            "tish compile-module only supports --target js (got '{}').",
            args.target
        ));
    }
    if args.format != "esm" {
        return Err(format!(
            "tish compile-module only supports --format esm (got '{}').",
            args.format
        ));
    }
    let input_path = Path::new(&args.file)
        .canonicalize()
        .map_err(|e| format!("Cannot resolve {}: {}", args.file, e))?;
    if input_path.extension().map(|e| e != "tish").unwrap_or(true) {
        return Err(format!(
            "tish compile-module expects a .tish file (got '{}').",
            args.file
        ));
    }
    let want_map = !args.no_source_map;
    // A source map needs unmerged statement order, so it forces no optimization (same rule as
    // `build --target js --source-map`).
    let optimize = !args.no_optimize && !want_map;
    let import_rewrite = if args.vite_dev {
        tishlang_compile_js::ImportRewrite::ViteDev
    } else {
        tishlang_compile_js::ImportRewrite::Disk
    };
    let project_root = args
        .project_root
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| input_path.parent().map(Path::to_path_buf));
    let bundle = tishlang_compile_js::compile_module_esm(
        &input_path,
        project_root.as_deref(),
        optimize,
        import_rewrite,
        want_map,
        &args.jsx_import_source,
    )
    .map_err(|e| format!("{}", e))?;

    if let Some(map_json) = bundle.source_map_json {
        let map: serde_json::Value = serde_json::from_str(&map_json)
            .map_err(|e| format!("Internal: source map is not valid JSON: {}", e))?;
        let envelope = serde_json::json!({ "js": bundle.js, "map": map });
        let line = serde_json::to_string(&envelope)
            .map_err(|e| format!("Cannot serialize compile-module output: {}", e))?;
        println!("{}", line);
    } else {
        print!("{}", bundle.js);
    }
    Ok(())
}

#[allow(clippy::vec_init_then_push, clippy::too_many_arguments)] // build_file maps CLI build flags 1:1
fn build_file(
    input_path: &str,
    output_path: &str,
    target: &str,
    native_backend: &str,
    cli_features: &[String],
    no_optimize: bool,
    source_map: bool,
    ios_triple: Option<&str>,
    crate_type: &str,
    format: &str,
    jsx_import_source: &str,
    types: bool,
) -> Result<(), String> {
    let optimize = !no_optimize;
    let input_path = Path::new(input_path)
        .canonicalize()
        .map_err(|e| format!("Cannot resolve {}: {}", input_path, e))?;

    let is_js = input_path.extension().map(|e| e == "js") == Some(true);

    // #793: `--check` / `TISH_CHECK` is a front-end pass for every target. The Rust native codegen
    // (native, gba, rust-lib) already runs it; every other target runs it here.
    let rust_codegen =
        matches!(target, "native" | "gba" | "rust-lib") && native_backend == "rust";
    let check_mode = std::env::var("TISH_CHECK").unwrap_or_default();
    if !rust_codegen && !is_js && !check_mode.is_empty() && check_mode != "0" {
        let root = input_path.parent();
        let modules = tishlang_compile::resolve_project(&input_path, root)?;
        tishlang_compile::detect_cycles(&modules)?;
        let program = tishlang_compile::merge_modules(modules)?.program;
        tishlang_compile::gradual_type_check(&program).map_err(|e| e.to_string())?;
    }

    if target == "js" {
        return compile_to_js(
            &input_path,
            output_path,
            optimize,
            source_map,
            format,
            jsx_import_source,
            types,
        );
    }
    if types {
        return Err("tish build --types needs --target js --format esm.".into());
    }

    // `wasm-gpu` (#277): same pipeline as `wasm` but builds the `--features gpu` WebGPU runtime and
    // emits a `start(chunk, host)` loader that bootstraps WebGPU into the `host` global.
    let wasm_gpu = target == "wasm-gpu";

    if (target == "wasm" || wasm_gpu) && is_js {
        let source = fs::read_to_string(&input_path).map_err(|e| format!("{}", e))?;
        let program = tishlang_js_to_tish::convert(&source).map_err(|e| format!("{}", e))?;
        return tishlang_wasm::compile_program_to_wasm(
            &program,
            Path::new(output_path),
            optimize,
            wasm_gpu,
        )
        .map_err(|e| format!("{}", e));
    }

    if target == "wasm" || wasm_gpu {
        let project_root = input_path.parent().and_then(|p| {
            if p.file_name().and_then(|n| n.to_str()) == Some("src") {
                p.parent()
            } else {
                Some(p)
            }
        });
        return tishlang_wasm::compile_to_wasm(
            &input_path,
            project_root,
            Path::new(output_path),
            optimize,
            wasm_gpu,
        )
        .map_err(|e| e.to_string());
    }

    if target == "wasi" {
        let project_root = input_path.parent().and_then(|p| {
            if p.file_name().and_then(|n| n.to_str()) == Some("src") {
                p.parent()
            } else {
                Some(p)
            }
        });
        let features = native_build_features_from_cli(cli_features);
        return tishlang_wasm::compile_to_wasi(
            &input_path,
            project_root,
            Path::new(output_path),
            optimize,
            &features,
        )
        .map_err(|e| e.to_string());
    }

    if target == "bytecode" {
        let project_root = input_path.parent().and_then(|p| {
            if p.file_name().and_then(|n| n.to_str()) == Some("src") {
                p.parent()
            } else {
                Some(p)
            }
        });
        return tishlang_wasm::compile_to_bytecode(
            &input_path,
            project_root,
            Path::new(output_path),
            optimize,
        )
        .map_err(|e| e.to_string());
    }

    if target != "native" && target != "gba" && target != "rust-lib" {
        return Err(format!(
            "Unknown target: {}. Use 'native', 'gba', 'rust-lib', 'js', 'wasm', 'wasm-gpu', 'wasi', or 'bytecode'.",
            target
        ));
    }

    let project_root = input_path.parent().map(|p| {
        if p.file_name().and_then(|n| n.to_str()) == Some("src") {
            p.parent().unwrap_or(p)
        } else {
            p
        }
    });
    let features: Vec<String> = native_build_features_from_cli(cli_features);

    let build_config = if target == "gba" {
        if is_js {
            return Err("tish build --target gba requires a .tish entry file.".to_string());
        }
        tishlang_native::NativeBuildConfig::gba()
    } else if target == "rust-lib" {
        if is_js {
            return Err("tish build --target rust-lib requires a .tish entry file.".to_string());
        }
        tishlang_native::NativeBuildConfig::rust_lib()
    } else if let Some(triple) = ios_triple {
        tishlang_native::NativeBuildConfig::ios_staticlib(triple)
    } else if crate_type == "staticlib" {
        tishlang_native::NativeBuildConfig {
            artifact: tishlang_native::NativeArtifact::StaticLib,
            cargo_target: None,
            emit_mode: tishlang_compile::NativeEmitMode::EmbeddedLib,
        }
    } else if crate_type == "cdylib" {
        if is_js {
            return Err("--crate-type cdylib requires a .tish entry file.".to_string());
        }
        tishlang_native::NativeBuildConfig::ffi_module()
    } else if crate_type != "bin" {
        return Err(format!(
            "Unknown --crate-type: {}. Use 'bin', 'staticlib' or 'cdylib'.",
            crate_type
        ));
    } else {
        tishlang_native::NativeBuildConfig::desktop()
    };
    // Release builds name the triple so the binary targets the platform baseline instead of the
    // build machine's CPU, and so one host can build each slice of a universal binary.
    let mut build_config = build_config;
    if build_config.cargo_target.is_none() {
        if let Ok(triple) = std::env::var("TISH_NATIVE_CARGO_TARGET") {
            if !triple.is_empty() {
                build_config.cargo_target = Some(triple);
            }
        }
    }

    if is_js {
        let source = fs::read_to_string(&input_path).map_err(|e| format!("{}", e))?;
        let program = tishlang_js_to_tish::convert(&source).map_err(|e| format!("{}", e))?;
        if build_config.artifact != tishlang_native::NativeArtifact::Bin {
            return Err(
                "--crate-type staticlib / --ios-triple require a .tish entry file.".to_string(),
            );
        }
        tishlang_native::compile_program_to_native(
            &program,
            project_root,
            Path::new(output_path),
            &features,
            native_backend,
            optimize,
        )
        .map_err(|e| e.to_string())?;
    } else {
        tishlang_native::compile_to_native_with_config(
            &input_path,
            project_root,
            Path::new(output_path),
            &features,
            native_backend,
            optimize,
            &build_config,
        )
        .map_err(|e| e.to_string())?;
    }

    // `rust-lib` writes a crate DIRECTORY at `-o`, and already reported it — the artifact-path
    // rewriting below is all about locating a single built file, which does not apply.
    if build_config.artifact == tishlang_native::NativeArtifact::RustLib {
        return Ok(());
    }
    if build_config.artifact == tishlang_native::NativeArtifact::FfiModule {
        println!("Built tish FFI module: {}", output_path);
        return Ok(());
    }

    let out_name = Path::new(output_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("tish_out");
    let built_path = if build_config.artifact == tishlang_native::NativeArtifact::StaticLib {
        if output_path.ends_with('/') || Path::new(output_path).is_dir() {
            Path::new(output_path).join(format!("lib{out_name}.a"))
        } else if output_path.ends_with(".a") {
            Path::new(output_path).to_path_buf()
        } else {
            Path::new(output_path).with_extension("a")
        }
    } else if output_path.ends_with('/') || Path::new(output_path).is_dir() {
        Path::new(output_path).join(out_name)
    } else {
        Path::new(output_path).to_path_buf()
    };
    println!("Built: {}", built_path.display());
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use clap::Parser;

    use crate::cli_help::{Cli, Commands};

    use super::argv_with_implicit_run;

    #[test]
    fn implicit_run_inserts_run_before_file() {
        let argv = argv_with_implicit_run(vec!["tish".to_string(), "hello.tish".to_string()]);
        let cli = Cli::try_parse_from(argv).unwrap();
        match cli.command {
            Some(Commands::Run(a)) => assert_eq!(a.file, "hello.tish"),
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_collects_trailing_script_args() {
        // `tish run main.tish a --flag` → file=main.tish, script_args=[a, --flag] (#88).
        let cli = Cli::try_parse_from(vec![
            "tish".to_string(),
            "run".to_string(),
            "main.tish".to_string(),
            "a".to_string(),
            "--flag".to_string(),
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Run(a)) => {
                assert_eq!(a.file, "main.tish");
                assert_eq!(a.script_args, vec!["a".to_string(), "--flag".to_string()]);
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_options_before_file_still_parse() {
        // tish options come BEFORE the file; everything after the file is the script's. (#88)
        let cli = Cli::try_parse_from(vec![
            "tish".to_string(),
            "run".to_string(),
            "--backend".to_string(),
            "interp".to_string(),
            "main.tish".to_string(),
            "x".to_string(),
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Run(a)) => {
                assert_eq!(a.backend, "interp");
                assert_eq!(a.file, "main.tish");
                assert_eq!(a.script_args, vec!["x".to_string()]);
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn explicit_subcommand_not_treated_as_file() {
        let argv = argv_with_implicit_run(vec!["tish".to_string(), "repl".to_string()]);
        let cli = Cli::try_parse_from(argv).unwrap();
        assert!(matches!(cli.command, Some(Commands::Repl(_))));
    }

    #[test]
    fn build_js_target_parses() {
        let cli = Cli::try_parse_from(["tish", "build", "m.tish", "--target", "js", "-o", "x.js"])
            .unwrap();
        match cli.command {
            Some(Commands::Build(a)) => assert_eq!(a.file, "m.tish"),
            _ => panic!("expected Build"),
        }
    }

    #[test]
    fn native_build_features_split_commas_and_expand_full() {
        use super::native_build_features_from_cli;
        // Issue #209: a comma-joined value was treated as one opaque feature, so has_feature("http")
        // was false and the native http imports were skipped (async `fetch` failed to compile).
        let f = native_build_features_from_cli(&["http,timers,process".to_string()]);
        for cap in ["http", "timers", "process"] {
            assert!(f.iter().any(|s| s == cap), "missing `{cap}` in {f:?}");
        }
        // `full` expands to every capability, matching `tish run`.
        let full = native_build_features_from_cli(&["full".to_string()]);
        for cap in ["http", "timers", "fs", "process", "regex", "ws", "tty"] {
            assert!(
                full.iter().any(|s| s == cap),
                "`full` missing `{cap}` in {full:?}"
            );
        }
    }

    #[test]
    fn run_stdin_marker_parses_as_file() {
        let cli = Cli::try_parse_from(["tish", "run", "-"]).unwrap();
        match cli.command {
            Some(Commands::Run(a)) => assert_eq!(a.file, "-"),
            _ => panic!("expected Run"),
        }
    }
}

fn dump_ast(path: &str, ignore_indent: bool) -> Result<(), String> {
    let source = fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {}", path, e))?;
    // The `--ignore-indent` flag ORs with the `TISH_IGNORE_INDENT` env var, mirroring how
    // `--no-optimize` combines with `TISH_NO_OPTIMIZE`.
    let ignore_indent = ignore_indent || tishlang_parser::LexerOptions::from_env().ignore_indent;
    let program = tishlang_parser::parse_with_options(
        &source,
        tishlang_parser::LexerOptions { ignore_indent },
    )?;
    println!("{:#?}", program);
    Ok(())
}
