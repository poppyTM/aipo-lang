//! WebAssembly (Wasm 2.0 / WASI) binary module emitter and execution foundation for Aipo (ADP-013).

mod analysis;
mod binary;
pub mod compiler;
pub mod emitter;
mod encoding;
pub mod error;
mod json;
mod path;
mod random;
pub mod runner;
mod runtime;
pub mod types;
mod unicode;
mod unicode_tables;
mod url;

pub use compiler::compile_hir;
pub use emitter::WasmEmitter;
pub use error::WasmCompileError;
pub use runner::{
    WasmExecutionOptions, WasmRuntimeError, disassemble_wasm, execute_wasm, execute_wasm_with_fuel,
    execute_wasm_with_options,
};
pub use types::{WasmFnType, WasmType};
pub use wasm_encoder::Instruction;
