#![cfg(feature = "wasmtime")]

//! Fault reporting for the cases the emitter can name.
//!
//! A Wasm trap carries no value, so the backend records a fault code in a module
//! global before trapping and the runner turns it back into the diagnostic the
//! stack VM prints. Programs that finish with a pending failure are checked the
//! same way, because the failure lives in globals rather than the return value.

use aipo_hir::lower;
use aipo_source::{Source, SourceId};
use aipo_syntax::parse;
use aipo_wasm::{WasmExecutionOptions, compile_hir, execute_wasm_with_options};

fn run(source_code: &str) -> Result<String, String> {
    let source = Source::new(SourceId::next(), "test.aipo", source_code);
    let (ast, diagnostics) = parse(&source);
    assert!(diagnostics.is_empty(), "parse diagnostics: {diagnostics:?}");
    let hir = lower(ast);
    let bytes = compile_hir(&hir).expect("compilation to Wasm succeeds");
    let mut output = Vec::new();
    execute_wasm_with_options(&bytes, &mut output, WasmExecutionOptions::default())
        .map(|_| String::from_utf8_lossy(&output).into_owned())
        .map_err(|error| error.to_string())
}

#[test]
fn string_native_rejects_a_statically_wrong_argument() {
    let error = run(r#"io.println(string.len(42))"#).expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn math_native_rejects_a_statically_wrong_argument() {
    let error = run(r#"io.println(math.abs("x"))"#).expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn out_of_range_index_reports_the_vm_code() {
    let error = run("let items = [1, 2, 3]\nio.println(items[10])").expect_err("must fault");
    assert!(error.contains("AIPO_RT_INDEX_OUT_OF_RANGE"), "{error}");
}

#[test]
fn invariant_violation_reports_the_vm_code() {
    let source = r#"
struct Player {
    name
    health
}

Player:init(name, health) {
    self.name = name
    self.health = health
}

Player:invariant {
    self.health >= 0
    self.health <= 100
}

let invalid = Player{name = "z", health = 500}
io.println(invalid.health)
"#;
    let error = run(source).expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn pending_failure_is_reported_after_the_program_ends() {
    // The failure is raised in an argument position, so it never becomes the
    // program's value; the runner still has to report it.
    let error = run(r#"io.println(math.clamp(5, 3, 0))"#).expect_err("must fault");
    assert!(error.contains("AIPO_RT_FAILURE_UNCAUGHT"), "{error}");
}
