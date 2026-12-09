//! WebAssembly compiler lowering Aipo HIR to standard Wasm binary modules (ADP-013).

use crate::analysis::*;
use crate::emitter::WasmEmitter;
use crate::error::WasmCompileError;
use crate::runtime::*;
use crate::types::{WasmFnType, WasmType};
use aipo_ast::{BinaryOp, Literal, UnaryOp};
use aipo_hir::{
    HirAttemptStmt, HirCallArg, HirExpr, HirFunctionDecl, HirIfStmt, HirItem, HirMatchStmt,
    HirParam, HirProgram, HirStmt,
};
use aipo_lexer::{parse_float_literal, parse_int_literal};
use aipo_source::SourceSpan;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use wasm_encoder::{BlockType, ConstExpr, Function, GlobalType, Instruction, MemArg, ValType};

/// Represents a frame in the WebAssembly structured control stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlFrame {
    /// Outer block of a loop (target for forward `break`).
    LoopBreak,
    /// Loop header (target for backward `continue`).
    LoopContinue,
    /// Step/increment block of a `repeat` loop (target for `continue`).
    RepeatStep,
    /// Standard structured block (e.g., `if` condition or inline block).
    Block,
    /// Handler block of an `attempt` statement (target for failure propagation).
    AttemptHandler,
}

/// High-level type tag for local variables to disambiguate field accesses, string properties, and function pointers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LocalKind {
    Unknown,
    None,
    Int,
    Float,
    Bool,
    String,
    Struct(String),
    Fn(u32),
    Task,
    /// A `Range` value produced by the `..` operator.
    Range,
    /// A `List` value, carrying the element kind.
    ///
    /// The element kind is what lets `each x in names` print a string instead of
    /// the pointer it occupies: a list element is staged in an `i64` slot, so the
    /// storage type alone cannot tell a `String` from an `Int`.
    List(Box<LocalKind>),
    /// A `Dict` value, carrying the key kind and the value kind.
    ///
    /// The key kind is separate because `keys()` yields keys: an `Int`-keyed
    /// dictionary must not print its keys as text.
    Dict(Box<LocalKind>, Box<LocalKind>),
    /// A `Bytes` value produced by `Bytes(len)`.
    Bytes,
    /// A tagged JSON tree node from `json.parse` (`[tag][payload]` record).
    /// Operations on it beyond print/index/field/len/stringify are refused:
    /// the tag is only readable through those helpers.
    Json,
    /// A value whose declared contract is `T?`: it is either a `T` or `none`.
    ///
    /// A type test cannot answer statically for this one, so `is T` narrows the
    /// static part and the runtime `none` sentinel decides the rest.
    Nullable(Box<LocalKind>),
    /// A variable a closure captures: the frame's slot holds the address of an
    /// eight-byte cell, and the inner kind is the value stored there. The
    /// `WasmType` is the representation of that value, which is what a load and
    /// a store need.
    ///
    /// A capture is shared, not copied: `fn bump` and `fn describe` in the same
    /// frame must observe the same `count`, and every iteration of a loop that
    /// creates a closure must own its own cell.
    Cell(WasmType, Box<LocalKind>),
}

/// Whether a kind the compiler already knows cannot be read as a string.
///
/// The Wasm backend has no runtime kind tag for ordinary values, so a mismatch
/// between a native's declared parameter and the argument it receives cannot be
/// detected at run time. When the argument's kind is statically known, the trap
/// is emitted at the call site instead of reinterpreting the bits as a pointer.
fn statically_not_string(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::String => false,
        LocalKind::Cell(_, inner) => statically_not_string(inner),
        _ => true,
    }
}

/// The numeric counterpart of [`statically_not_string`] for `math.*`.
fn statically_not_numeric(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::Int | LocalKind::Float => false,
        LocalKind::Cell(_, inner) => statically_not_numeric(inner),
        _ => true,
    }
}

/// Whether a value of this kind is provably not a `Bytes`.
///
/// `encoding.utf8_decode` insists on bytes — a `String` is a `TypeMismatch` in
/// canon — so a kind that is concrete and different lets the emitter trap.
fn statically_not_bytes(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::Bytes => false,
        LocalKind::Cell(_, inner) => statically_not_bytes(inner),
        _ => true,
    }
}

/// Whether a value of this kind can be neither a `String` nor a `Bytes`.
///
/// `encoding.*_encode` accepts both, so only a kind that is provably something
/// else lets the emitter trap up front.
fn statically_not_text_or_bytes(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::String | LocalKind::Bytes => false,
        LocalKind::Cell(_, inner) => statically_not_text_or_bytes(inner),
        _ => true,
    }
}

/// Whether a value of this kind can be neither a `String` nor a `List`.
///
/// `path.join` accepts strings and lists of strings, so only a kind that is
/// provably something else lets the emitter trap up front.
fn statically_not_string_or_list(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::String | LocalKind::List(_) => false,
        LocalKind::Cell(_, inner) => statically_not_string_or_list(inner),
        _ => true,
    }
}

/// Whether a value of this kind is provably not a `Bool`.
fn statically_not_bool(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::Bool => false,
        LocalKind::Cell(_, inner) => statically_not_bool(inner),
        _ => true,
    }
}

/// Whether a value of this kind is provably not an `Int`.
///
/// Integer `binary.write_*` values and indexes insist on `Int` (or `Byte`,
/// which this backend carries as an int), so a concrete other kind traps.
fn statically_not_int(kind: &LocalKind) -> bool {
    match kind {
        LocalKind::Unknown | LocalKind::Nullable(_) => false,
        LocalKind::Int => false,
        LocalKind::Cell(_, inner) => statically_not_int(inner),
        _ => true,
    }
}

/// Whether two kinds share the `i32` representation but render differently.
///
/// `Bytes` prints as `<bytes>` while a `String` prints its payload, and `i32`
/// cannot tell them apart, so `or_else` answering either one at runtime would
/// have to guess how to print the result.
fn ambiguous_i32_kinds(left: &LocalKind, right: &LocalKind) -> bool {
    fn handle(kind: &LocalKind) -> Option<&'static str> {
        match kind {
            LocalKind::String => Some("String"),
            LocalKind::Bytes => Some("Bytes"),
            LocalKind::Bool => Some("Bool"),
            LocalKind::List(_) => Some("List"),
            LocalKind::Dict(..) => Some("Dict"),
            LocalKind::Struct(_) => Some("Struct"),
            LocalKind::Fn(_) => Some("Function"),
            LocalKind::Task => Some("Task"),
            LocalKind::Range => Some("Range"),
            _ => None,
        }
    }
    match (handle(left), handle(right)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// Registers one runtime helper: a type, a body, an export and a table entry.
///
/// Every helper in this backend is added the same four steps, and each one has to
/// happen in the same order, so the boilerplate is folded into one place.
fn add_runtime_helper(
    emitter: &mut WasmEmitter,
    functions: &mut FunctionTable,
    name: &str,
    params: &[WasmType],
    results: &[WasmType],
    build: impl FnOnce() -> Function,
) -> u32 {
    let fn_type = WasmFnType::new(params.to_vec(), results.to_vec());
    let type_idx = emitter.add_type(fn_type.clone());
    let func_idx = emitter.add_function(type_idx, build());
    emitter.export_function(name, func_idx);
    functions.insert(name.to_string(), (func_idx, type_idx, fn_type));
    func_idx
}

/// Whether the VM would reject `op` for these two operand kinds.
///
/// The answer is only trusted when both kinds are concrete: `Unknown` means the
/// compiler cannot prove the runtime value, and `Nullable` may still hold
/// `none`, so both answer `false` and leave the dynamic path in place. `Cell` is
/// unwrapped because a captured local is read as its inner kind.
///
/// A `true` here means the operation faults in the VM for every value of these
/// kinds, which lets the emitter replace a reinterpretation of the bits (an
/// address, a boolean, the `none` sentinel) with the canonical fault.
fn binary_pair_provably_invalid(op: BinaryOp, left: &LocalKind, right: &LocalKind) -> bool {
    fn strip(kind: &LocalKind) -> &LocalKind {
        match kind {
            LocalKind::Cell(_, inner) => strip(inner),
            // An optional `T` is a `T` or `none`: the operation is rejected for
            // every value of the pair exactly when it is rejected for `T`, and
            // `none` itself is caught by the runtime guard.
            LocalKind::Nullable(inner) => strip(inner),
            other => other,
        }
    }
    let left = strip(left);
    let right = strip(right);
    if matches!(left, LocalKind::Unknown) || matches!(right, LocalKind::Unknown) {
        return false;
    }
    let numeric = |kind: &LocalKind| matches!(kind, LocalKind::Int | LocalKind::Float);
    let int = |kind: &LocalKind| matches!(kind, LocalKind::Int);
    let valid = match op {
        BinaryOp::Add => {
            (numeric(left) && numeric(right))
                || (matches!(left, LocalKind::String) && matches!(right, LocalKind::String))
                || (matches!(left, LocalKind::List(_)) && matches!(right, LocalKind::List(_)))
        }
        BinaryOp::Div => numeric(left) && numeric(right),
        BinaryOp::IntDiv | BinaryOp::Mod => int(left) && int(right),
        BinaryOp::Less | BinaryOp::LessEqual | BinaryOp::Greater | BinaryOp::GreaterEqual => {
            (numeric(left) && numeric(right))
                || (matches!(left, LocalKind::String) && matches!(right, LocalKind::String))
        }
        _ => true,
    };
    !valid
}

/// Traps when an operand the compiler proved optional holds `none`.
///
/// The VM faults on `none + 1` and on `"a" + none`; the Wasm representation
/// keeps `none` as the `Int` sentinel or a null pointer, which the operator
/// would otherwise consume as a number or a string. Call it with the operand on
/// top of the stack; a value that is not `none` is left in place.
fn emit_none_guard(
    func: &mut Function,
    kind: &LocalKind,
    ty: WasmType,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    call_depth: usize,
) {
    fn nullable_inner(kind: &LocalKind) -> Option<&LocalKind> {
        match kind {
            LocalKind::Nullable(inner) => Some(inner),
            LocalKind::Cell(_, inner) => nullable_inner(inner),
            _ => None,
        }
    }
    let Some(inner) = nullable_inner(kind) else {
        return;
    };
    match (inner, ty) {
        (LocalKind::Int, WasmType::I64) => {
            let slot = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
            func.instruction(&Instruction::LocalSet(slot));
            func.instruction(&Instruction::LocalGet(slot));
            func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
            func.instruction(&Instruction::I64Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot));
        }
        (
            LocalKind::String
            | LocalKind::List(_)
            | LocalKind::Dict(..)
            | LocalKind::Bytes
            | LocalKind::Struct(_)
            | LocalKind::Fn(_)
            | LocalKind::Task
            | LocalKind::Range,
            WasmType::I32,
        ) => {
            let slot = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
            func.instruction(&Instruction::LocalSet(slot));
            func.instruction(&Instruction::LocalGet(slot));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Empty));
            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot));
        }
        (LocalKind::Float, WasmType::F64) => {
            let slot = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
            func.instruction(&Instruction::LocalSet(slot));
            func.instruction(&Instruction::LocalGet(slot));
            func.instruction(&Instruction::I64ReinterpretF64);
            func.instruction(&Instruction::I64Const(crate::runtime::FLOAT_NONE_BITS));
            func.instruction(&Instruction::I64Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot));
        }
        (LocalKind::Bool, WasmType::I32) => {
            // A Bool handle is 0 or 1, so 2 is free to mean `none`.
            let slot = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
            func.instruction(&Instruction::LocalSet(slot));
            func.instruction(&Instruction::LocalGet(slot));
            func.instruction(&Instruction::I32Const(2));
            func.instruction(&Instruction::I32Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot));
        }
        _ => {}
    }
}

/// Function symbols and module bindings relevant to static semantic proofs.
pub(super) struct FunctionTable {
    pub(super) symbols: HashMap<String, (u32, u32, WasmFnType)>,
    pub(super) global_bindings: HashSet<String>,
    pub(super) declared_types: HashSet<String>,
    pub(super) declared_vars: HashSet<String>,
    /// Field kind by field name, with the type that declares it: `u.name` needs the
    /// kind, and `String` and `List` share one storage type.
    pub(super) field_kinds: HashMap<String, (String, LocalKind)>,
    /// Default expression per field, by `Type.field`.
    ///
    /// A constructor may omit an initialised field, and canon fills it from the
    /// declaration; without this the slot kept the allocator's zeros.
    pub(super) field_defaults: HashMap<String, HirExpr>,
    /// Default expressions per parameter, by function name.
    ///
    /// Wasm cannot tell an omitted argument from a passed zero, so an omitted
    /// parameter is filled at the call site with its declared default rather than
    /// with a zero of the representation.
    pub(super) defaults: HashMap<String, Vec<Option<HirExpr>>>,
    /// Declared parameter names of each function, by the key used in `defaults`.
    ///
    /// A default may name an earlier parameter (`mirror = value`), and the call site
    /// compiles that default, so it needs the callee's names to bind them.
    pub(super) param_names: HashMap<String, Vec<String>>,
    /// Semantic kind of each function's result, by name.
    ///
    /// `Bool`, `String`, a struct and a `Bytes` handle all occupy `i32`, so the Wasm
    /// representation alone cannot say how to render a returned value. Without this,
    /// `io.println(p.alive())` printed an address instead of `true`.
    pub(super) return_kinds: HashMap<String, LocalKind>,
    /// Module-scope `let`/`var` bindings, as Wasm globals.
    ///
    /// A module binding is shared by the entry script and every function that
    /// names it, which a per-frame local cannot express. A Wasm global gives the
    /// one storage cell both sides read and write, so `total += n` inside a
    /// function is visible to the script that declared it.
    pub(super) module_globals: HashMap<String, (u32, WasmType, LocalKind)>,
    /// Struct types that declare an `invariant()` hook.
    pub(super) invariant_types: HashSet<String>,
    /// Written parameter contracts, by function name, in declaration order.
    ///
    /// Wasm cannot verify a contract dynamically, so the backend refuses a call whose
    /// argument provably contradicts one of these instead of compiling a program that
    /// means something the other backends would fault on.
    pub(super) declared_param_types: HashMap<String, Vec<Option<aipo_ast::TypeAnnotation>>>,
    /// Semantic kind of each declared parameter, by function name.
    ///
    /// An unannotated parameter that receives an `i32` may hold a `String`, a
    /// `List`, a `Dict` or a struct, and the representation alone cannot tell them
    /// apart. Without this, `fn size(xs) { return len(xs) }` lowered `len` through
    /// the String path and printed a byte count.
    pub(super) param_kinds: HashMap<String, Vec<Option<LocalKind>>>,
    /// Captured cells of each closure body, in environment-slot order.
    ///
    /// A closure body is emitted as its own frame, so the names it does not
    /// declare have to arrive through the environment the creation site built.
    pub(super) captures: HashMap<String, Vec<(String, WasmType, LocalKind)>>,
    /// Frame locals a nested closure captures, i.e. the ones that live in a cell.
    pub(super) boxed: HashMap<String, HashSet<String>>,
    /// The source binding a nested `fn` body calls itself through, so recursion
    /// inside the closure reads the record the creation site stored.
    pub(super) self_binding: HashMap<String, String>,
    /// Required operations of each interface, as caller-visible arities.
    ///
    /// Canon makes an interface structural: a value satisfies it by exposing the
    /// operations it names. The runtime asks that question at the boundary, but
    /// Wasm has no tagged values, so the backend answers it statically when the
    /// argument is a declared struct and refuses what could only fault later.
    pub(super) interfaces: HashMap<String, Vec<(String, usize)>>,
    /// Operations each type exposes through `impl` and `Type::[fn]`, by type name.
    pub(super) type_operations: HashMap<String, Vec<(String, usize)>>,
}

impl FunctionTable {
    fn new(program: &HirProgram) -> Self {
        let mut declared_vars = HashSet::new();
        collect_declared_vars(&program.statements, &mut declared_vars);
        for item in &program.items {
            match item {
                HirItem::Fn(decl) => {
                    declared_vars.insert(decl.name.clone());
                    for param in &decl.params {
                        declared_vars.insert(param.name.clone());
                    }
                    collect_declared_vars(&decl.body, &mut declared_vars);
                }
                HirItem::Impl(imp) => {
                    for m in &imp.methods {
                        for param in &m.params {
                            declared_vars.insert(param.name.clone());
                        }
                        collect_declared_vars(&m.body, &mut declared_vars);
                    }
                }
                _ => {}
            }
        }

        let mut interfaces: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        let mut type_operations: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for item in &program.items {
            match item {
                HirItem::Interface(decl) => {
                    interfaces.insert(
                        decl.name.clone(),
                        decl.methods
                            .iter()
                            .map(|method| {
                                (method.name.clone(), caller_visible_arity(&method.params))
                            })
                            .collect(),
                    );
                }
                HirItem::Impl(imp) => {
                    let operations = type_operations.entry(imp.target.clone()).or_default();
                    for method in &imp.methods {
                        operations
                            .push((method.name.clone(), caller_visible_arity(&method.params)));
                    }
                }
                HirItem::Batch(binding) => {
                    for function_name in &binding.functions {
                        let Some(source) = program.items.iter().find_map(|it| match it {
                            HirItem::Fn(decl) if &decl.name == function_name => Some(decl),
                            _ => None,
                        }) else {
                            continue;
                        };
                        type_operations
                            .entry(binding.target.clone())
                            .or_default()
                            .push((function_name.clone(), caller_visible_arity(&source.params)));
                    }
                }
                _ => {}
            }
        }

        Self {
            symbols: HashMap::new(),
            global_bindings: program
                .statements
                .iter()
                .filter_map(|statement| match statement {
                    HirStmt::Let(name, ..) | HirStmt::Var(name, ..) => Some(name.clone()),
                    _ => None,
                })
                .collect(),
            field_kinds: HashMap::new(),
            field_defaults: HashMap::new(),
            declared_types: program
                .items
                .iter()
                .filter_map(|item| match item {
                    HirItem::Struct(declaration) => Some(declaration.name.clone()),
                    HirItem::Enum(declaration) => Some(declaration.name.clone()),
                    _ => None,
                })
                .collect(),
            declared_vars,
            param_names: program
                .items
                .iter()
                .flat_map(|item| match item {
                    HirItem::Fn(decl) => vec![(
                        decl.name.clone(),
                        decl.params.iter().map(|p| p.name.clone()).collect(),
                    )],
                    HirItem::Impl(imp) => imp
                        .init
                        .iter()
                        .map(|init| {
                            (
                                format!("{}.init", imp.target),
                                init.params.iter().map(|p| p.name.clone()).collect(),
                            )
                        })
                        .collect(),
                    _ => Vec::new(),
                })
                .collect(),
            return_kinds: HashMap::new(),
            module_globals: HashMap::new(),
            declared_param_types: program
                .items
                .iter()
                .filter_map(|item| match item {
                    HirItem::Fn(decl) => Some((
                        decl.name.clone(),
                        decl.params
                            .iter()
                            .map(|param| param.type_annotation.clone())
                            .collect(),
                    )),
                    _ => None,
                })
                .collect(),
            invariant_types: program
                .items
                .iter()
                .filter_map(|item| match item {
                    HirItem::Impl(imp) if imp.invariant.is_some() => Some(imp.target.clone()),
                    _ => None,
                })
                .collect(),
            param_kinds: HashMap::new(),
            captures: HashMap::new(),
            boxed: HashMap::new(),
            self_binding: HashMap::new(),
            interfaces,
            type_operations,
            defaults: program
                .items
                .iter()
                .flat_map(|item| match item {
                    HirItem::Fn(decl) => vec![(
                        decl.name.clone(),
                        decl.params
                            .iter()
                            .map(|param| param.default.clone())
                            .collect(),
                    )],
                    // `Type:init` is compiled as `Type.init`, so its defaults belong
                    // under that key; a construction site looks them up the same way a
                    // free-function call does.
                    HirItem::Impl(imp) => imp
                        .init
                        .iter()
                        .map(|init| {
                            (
                                format!("{}.init", imp.target),
                                init.params
                                    .iter()
                                    .map(|param| param.default.clone())
                                    .collect(),
                            )
                        })
                        .collect(),
                    _ => Vec::new(),
                })
                .collect(),
        }
    }

    pub(super) fn builtin_is_unshadowed(&self, name: &str) -> bool {
        !self.symbols.contains_key(name)
            && !self.global_bindings.contains(name)
            && !self.declared_types.contains(name)
    }
}

impl Deref for FunctionTable {
    type Target = HashMap<String, (u32, u32, WasmFnType)>;
    fn deref(&self) -> &Self::Target {
        &self.symbols
    }
}

impl DerefMut for FunctionTable {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.symbols
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_dict_key_pair(
    key: &HirExpr,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    let key_kind = infer_expr_kind(key, locals, functions, table_indices, anon_map);
    let key_ty = compile_expr(
        key,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    let raw_slot = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
    if matches!(key_kind, LocalKind::String) {
        // Keep the pointer for the raw key, and hash a copy for lookup.
        let ptr_slot = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
        coerce_type(func, key_ty, WasmType::I32);
        func.instruction(&Instruction::LocalSet(ptr_slot));
        func.instruction(&Instruction::LocalGet(ptr_slot));
        func.instruction(&Instruction::I64ExtendI32U);
        func.instruction(&Instruction::LocalSet(raw_slot));
        // Push in the callee's order: hash first, then the raw key.
        func.instruction(&Instruction::LocalGet(ptr_slot));
        let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
        func.instruction(&Instruction::Call(string_hash_idx));
        func.instruction(&Instruction::LocalGet(raw_slot));
    } else {
        // A scalar key hashes to itself, so the two pushes carry the same value.
        coerce_type(func, key_ty, WasmType::I64);
        func.instruction(&Instruction::LocalSet(raw_slot));
        func.instruction(&Instruction::LocalGet(raw_slot));
        func.instruction(&Instruction::LocalGet(raw_slot));
    }
    Ok(())
}

/// Refuses a call whose argument provably violates a declared parameter contract.
///
/// Wasm has no runtime type tags, so a contract cannot be verified dynamically the
/// way the VM verifies it. What it *can* do is refuse the cases where the argument's
/// kind already contradicts the declared type: passing an `Int` where the parameter
/// says `Shape` is a boundary violation on every engine, and this backend must not
/// silently compile a program that means something else.
///
/// A value of an unknown kind still passes — refusing it would reject programs that
/// are valid at runtime, which is worse than deferring to the dynamic check the
/// other backends perform.
/// Collects the identifiers a nested body reads that its own scope does not bind.
///
/// Used to decide whether a nested `fn` would have to capture an enclosing local.
/// A shallow walk is enough: the body's own params and its declared locals are
/// excluded, everything else is a free read.
fn free_names_in_body(body: &[HirStmt]) -> HashSet<String> {
    fn walk_expr(expr: &HirExpr, bound: &HashSet<String>, out: &mut HashSet<String>) {
        match expr {
            HirExpr::Identifier(name, _) => {
                if !bound.contains(name) {
                    out.insert(name.clone());
                }
            }
            HirExpr::Binary(_, l, r, _) => {
                walk_expr(l, bound, out);
                walk_expr(r, bound, out);
            }
            HirExpr::Unary(_, inner, _)
            | HirExpr::Dot(inner, _, _)
            | HirExpr::QuestionDot(inner, _, _)
            | HirExpr::Await(inner, _)
            | HirExpr::Try(inner, _)
            | HirExpr::With(inner, _, _) => walk_expr(inner, bound, out),
            HirExpr::Call(callee, args, _) => {
                walk_expr(callee, bound, out);
                for arg in args {
                    walk_expr(&arg.value, bound, out);
                }
            }
            HirExpr::Index(t, i, _) => {
                walk_expr(t, bound, out);
                walk_expr(i, bound, out);
            }
            HirExpr::List(items, _) => items.iter().for_each(|e| walk_expr(e, bound, out)),
            HirExpr::Dict(entries, _) => entries.iter().for_each(|(k, v)| {
                walk_expr(k, bound, out);
                walk_expr(v, bound, out);
            }),
            HirExpr::Construct(_, fields, _) => {
                fields.iter().for_each(|(_, v)| walk_expr(v, bound, out));
            }
            HirExpr::If(c, t, e, _) => {
                walk_expr(c, bound, out);
                walk_expr(t, bound, out);
                walk_expr(e, bound, out);
            }
            HirExpr::OrElse(l, r, _) => {
                walk_expr(l, bound, out);
                walk_expr(r, bound, out);
            }
            HirExpr::Fn(_) | HirExpr::Literal(..) => {}
        }
    }

    fn walk_stmts(body: &[HirStmt], bound: &mut HashSet<String>, out: &mut HashSet<String>) {
        for stmt in body {
            match stmt {
                HirStmt::Let(name, e, _) | HirStmt::Var(name, e, _) => {
                    walk_expr(e, bound, out);
                    bound.insert(name.clone());
                }
                HirStmt::Assign(t, e, _) | HirStmt::CompoundAssign(_, t, e, _) => {
                    walk_expr(t, bound, out);
                    walk_expr(e, bound, out);
                }
                HirStmt::Expr(e) | HirStmt::Return(Some(e), _) | HirStmt::Fail(e, _) => {
                    walk_expr(e, bound, out)
                }
                HirStmt::If(s) => {
                    walk_expr(&s.condition, bound, out);
                    walk_stmts(&s.then_branch, &mut bound.clone(), out);
                    for (c, b) in &s.elif_branches {
                        walk_expr(c, bound, out);
                        walk_stmts(b, &mut bound.clone(), out);
                    }
                    if let Some(b) = &s.else_branch {
                        walk_stmts(b, &mut bound.clone(), out);
                    }
                }
                HirStmt::While(c, b, _) => {
                    walk_expr(c, bound, out);
                    walk_stmts(b, &mut bound.clone(), out);
                }
                HirStmt::Loop(b, _) | HirStmt::AwaitDo(b, _) => {
                    walk_stmts(b, &mut bound.clone(), out)
                }
                HirStmt::Repeat(c, _, b, _) => {
                    walk_expr(c, bound, out);
                    walk_stmts(b, &mut bound.clone(), out);
                }
                HirStmt::Each(vars, it, b, _) => {
                    walk_expr(it, bound, out);
                    let mut inner = bound.clone();
                    inner.extend(vars.iter().cloned());
                    walk_stmts(b, &mut inner, out);
                }
                HirStmt::Attempt(a) => {
                    walk_stmts(&a.body, &mut bound.clone(), out);
                    walk_stmts(&a.handler, &mut bound.clone(), out);
                }
                HirStmt::Match(m) => {
                    walk_expr(&m.target, bound, out);
                    for arm in &m.when_arms {
                        walk_stmts(&arm.body, &mut bound.clone(), out);
                    }
                    if let Some(b) = &m.else_arm {
                        walk_stmts(b, &mut bound.clone(), out);
                    }
                }
                HirStmt::FnDecl(d) => {
                    let mut inner = bound.clone();
                    inner.insert(d.name.clone());
                    inner.extend(d.params.iter().map(|p| p.name.clone()));
                    walk_stmts(&d.body, &mut inner, out);
                }
                _ => {}
            }
        }
    }

    let mut bound = HashSet::new();
    let mut out = HashSet::new();
    walk_stmts(body, &mut bound, &mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn check_declared_contracts(
    func_name: &str,
    args: &[HirCallArg],
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    structs: &HashMap<String, StructLayout>,
    span: SourceSpan,
) -> Result<(), WasmCompileError> {
    let Some(declared) = functions.declared_param_types.get(func_name) else {
        return Ok(());
    };
    let names = functions.param_names.get(func_name);
    for (position, annotation) in declared.iter().enumerate() {
        let Some(annotation) = annotation else {
            continue;
        };
        // Resolve the argument at this position: by name first, then by order.
        let argument = names
            .and_then(|names| names.get(position))
            .and_then(|param_name| {
                args.iter()
                    .find(|arg| arg.name.as_deref() == Some(param_name.as_str()))
            })
            .or_else(|| args.get(position));
        let Some(argument) = argument else {
            continue;
        };
        let kind = infer_expr_kind(&argument.value, locals, functions, table_indices, anon_map);
        let violated = match (&kind, annotation.name.as_str()) {
            (LocalKind::Unknown | LocalKind::None | LocalKind::Nullable(_), _) => false,
            (kind, "Int") => !matches!(kind, LocalKind::Int),
            (kind, "Float") => !matches!(kind, LocalKind::Float),
            (kind, "Bool") => !matches!(kind, LocalKind::Bool),
            (kind, "String") => !matches!(kind, LocalKind::String),
            (kind, "Bytes") => !matches!(kind, LocalKind::Bytes),
            (kind, "List") => !matches!(kind, LocalKind::List(_)),
            (kind, "Dict") => !matches!(kind, LocalKind::Dict(..)),
            (kind, "Range") => !matches!(kind, LocalKind::Range),
            (kind, "Task") => !matches!(kind, LocalKind::Task),
            // A declared struct, or an enum parent whose variants are registered as
            // `Parent.Variant`.
            (kind, nominal)
                if structs.contains_key(nominal)
                    || structs.keys().any(|name| {
                        name.split_once('.')
                            .is_some_and(|(parent, _)| parent == nominal)
                    }) =>
            {
                match kind {
                    // A variant satisfies its own parent's contract.
                    LocalKind::Struct(actual) => {
                        !(actual == nominal
                            || actual
                                .split_once('.')
                                .is_some_and(|(parent, _)| parent == nominal))
                    }
                    _ => true,
                }
            }
            // An interface contract: canon checks structurally that the value
            // exposes every declared operation with the same caller-visible
            // arity. A statically-known struct can be answered here; anything
            // else is left to the runtime, which still performs the check.
            (LocalKind::Struct(actual), interface)
                if functions.interfaces.contains_key(interface) =>
            {
                !satisfies_interface(functions, actual, interface)
            }
            // A type this backend cannot prove: leave it to runtime.
            _ => false,
        };
        if violated {
            return Err(WasmCompileError::UnsupportedExpr {
                message: format!(
                    "contract violation at parameter `{}`: argument {} does not satisfy `{}`",
                    names
                        .and_then(|n| n.get(position))
                        .cloned()
                        .unwrap_or_else(|| position.to_string()),
                    kind_label(&kind),
                    annotation.name
                ),
                span,
            });
        }
    }
    Ok(())
}

/// Methods that structurally mutate their receiver.
///
/// Canon makes mutating a collection while it is being iterated a fault, however
/// the mutation is spelled. Wasm cannot observe the iteration set the way the VM
/// does, so the direct form is refused at compile time instead of running on.
const MUTATING_METHODS: [&str; 6] = [
    "add",
    "insert",
    "remove",
    "remove_at",
    "remove_last",
    "clear",
];

/// Refuses an `each` body that directly mutates the collection it iterates.
///
/// The VM raises `MutationDuringIteration` when the iterated value's structure
/// changes, so a program shaped like this can only fault. Refusing it up front
/// keeps Wasm from printing output the VM never produces. Only the proved case is
/// refused: the iterable has to be a bare identifier and the mutation has to name
/// that same identifier without it being shadowed.
fn refuse_mutation_during_iteration(program: &HirProgram) -> Result<(), WasmCompileError> {
    let mut items: Vec<&[HirStmt]> = vec![&program.statements];
    for item in &program.items {
        match item {
            HirItem::Fn(decl) => items.push(&decl.body),
            HirItem::Impl(imp) => {
                for method in &imp.methods {
                    items.push(&method.body);
                }
                if let Some(init) = &imp.init {
                    items.push(&init.body);
                }
                if let Some(invariant) = &imp.invariant {
                    items.push(&invariant.body);
                }
            }
            _ => {}
        }
    }
    for body in items {
        walk_iteration_mutation(body)?;
    }
    Ok(())
}

fn walk_iteration_mutation(stmts: &[HirStmt]) -> Result<(), WasmCompileError> {
    for stmt in stmts {
        match stmt {
            HirStmt::Each(bindings, iterable, body, span) => {
                if let HirExpr::Identifier(name, _) = iterable
                    && !bindings.iter().any(|binding| binding == name)
                    && body_mutates_identifier(body, name)
                {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: format!("`{name}` is mutated inside the loop that iterates it"),
                        span: *span,
                    });
                }
                walk_iteration_mutation(body)?;
            }
            HirStmt::If(s) => {
                walk_iteration_mutation(&s.then_branch)?;
                for (_, branch) in &s.elif_branches {
                    walk_iteration_mutation(branch)?;
                }
                if let Some(branch) = &s.else_branch {
                    walk_iteration_mutation(branch)?;
                }
            }
            HirStmt::Match(s) => {
                for arm in &s.when_arms {
                    walk_iteration_mutation(&arm.body)?;
                }
                if let Some(arm) = &s.else_arm {
                    walk_iteration_mutation(arm)?;
                }
            }
            HirStmt::Loop(body, _)
            | HirStmt::While(_, body, _)
            | HirStmt::Repeat(_, _, body, _) => walk_iteration_mutation(body)?,
            HirStmt::Attempt(attempt) => {
                walk_iteration_mutation(&attempt.body)?;
                walk_iteration_mutation(&attempt.handler)?;
            }
            HirStmt::FnDecl(decl) => walk_iteration_mutation(&decl.body)?,
            HirStmt::AwaitDo(body, _) => walk_iteration_mutation(body)?,
            _ => {}
        }
    }
    Ok(())
}

/// Whether the loop body provably mutates `name` through that identifier.
///
/// A rebinding of the same name hides the iterated collection, so the body is
/// left alone in that case rather than refusing the wrong program.
fn body_mutates_identifier(stmts: &[HirStmt], name: &str) -> bool {
    if rebinds_name(stmts, name) {
        return false;
    }
    stmts.iter().any(|stmt| stmt_mutates_identifier(stmt, name))
}

fn rebinds_name(stmts: &[HirStmt], name: &str) -> bool {
    stmts.iter().any(|stmt| match stmt {
        HirStmt::Let(bound, ..) | HirStmt::Var(bound, ..) => bound == name,
        HirStmt::Each(bindings, ..) => bindings.iter().any(|binding| binding == name),
        HirStmt::Repeat(_, Some(binding), ..) => binding == name,
        HirStmt::FnDecl(decl) => decl.name == name,
        HirStmt::Attempt(attempt) => attempt.error_binding.as_deref() == Some(name),
        _ => false,
    })
}

fn stmt_mutates_identifier(stmt: &HirStmt, name: &str) -> bool {
    match stmt {
        HirStmt::Expr(expr) => expr_mutates_identifier(expr, name),
        HirStmt::Let(_, expr, _) | HirStmt::Var(_, expr, _) => expr_mutates_identifier(expr, name),
        HirStmt::Assign(target, value, _) | HirStmt::CompoundAssign(_, target, value, _) => {
            matches!(
                target,
                HirExpr::Index(base, _, _)
                    if matches!(&**base, HirExpr::Identifier(bound, _) if bound == name)
            ) || expr_mutates_identifier(target, name)
                || expr_mutates_identifier(value, name)
        }
        HirStmt::Return(Some(expr), _) | HirStmt::Fail(expr, _) => {
            expr_mutates_identifier(expr, name)
        }
        HirStmt::If(s) => {
            expr_mutates_identifier(&s.condition, name)
                || body_mutates_identifier(&s.then_branch, name)
                || s.elif_branches.iter().any(|(condition, branch)| {
                    expr_mutates_identifier(condition, name)
                        || body_mutates_identifier(branch, name)
                })
                || s.else_branch
                    .as_ref()
                    .is_some_and(|branch| body_mutates_identifier(branch, name))
        }
        HirStmt::Match(s) => {
            expr_mutates_identifier(&s.target, name)
                || s.when_arms.iter().any(|arm| {
                    arm.patterns.iter().any(|pattern| match pattern {
                        aipo_hir::HirMatchPattern::Value(expr) => {
                            expr_mutates_identifier(expr, name)
                        }
                        _ => false,
                    }) || arm
                        .guard
                        .as_ref()
                        .is_some_and(|guard| expr_mutates_identifier(guard, name))
                        || body_mutates_identifier(&arm.body, name)
                })
                || s.else_arm
                    .as_ref()
                    .is_some_and(|arm| body_mutates_identifier(arm, name))
        }
        HirStmt::Loop(body, _) => body_mutates_identifier(body, name),
        HirStmt::While(condition, body, _) => {
            expr_mutates_identifier(condition, name) || body_mutates_identifier(body, name)
        }
        HirStmt::Repeat(count, binding, body, _) => {
            expr_mutates_identifier(count, name)
                || (binding.as_deref() != Some(name) && body_mutates_identifier(body, name))
        }
        HirStmt::Each(bindings, iterable, body, _) => {
            expr_mutates_identifier(iterable, name)
                || (!bindings.iter().any(|binding| binding == name)
                    && body_mutates_identifier(body, name))
        }
        HirStmt::Attempt(attempt) => {
            body_mutates_identifier(&attempt.body, name)
                || (attempt.error_binding.as_deref() != Some(name)
                    && body_mutates_identifier(&attempt.handler, name))
        }
        HirStmt::AwaitDo(body, _) => body_mutates_identifier(body, name),
        _ => false,
    }
}

fn expr_mutates_identifier(expr: &HirExpr, name: &str) -> bool {
    match expr {
        HirExpr::Call(callee, args, _) => {
            matches!(
                &**callee,
                HirExpr::Dot(receiver, method, _)
                    if matches!(&**receiver, HirExpr::Identifier(bound, _) if bound == name)
                        && MUTATING_METHODS.contains(&method.as_str())
            ) || expr_mutates_identifier(callee, name)
                || args
                    .iter()
                    .any(|argument| expr_mutates_identifier(&argument.value, name))
        }
        HirExpr::Unary(_, inner, _)
        | HirExpr::Dot(inner, _, _)
        | HirExpr::QuestionDot(inner, _, _)
        | HirExpr::Await(inner, _)
        | HirExpr::Try(inner, _)
        | HirExpr::With(inner, _, _) => expr_mutates_identifier(inner, name),
        HirExpr::Binary(_, left, right, _) => {
            expr_mutates_identifier(left, name) || expr_mutates_identifier(right, name)
        }
        HirExpr::Index(base, index, _) => {
            expr_mutates_identifier(base, name) || expr_mutates_identifier(index, name)
        }
        HirExpr::List(items, _) => items.iter().any(|item| expr_mutates_identifier(item, name)),
        HirExpr::Dict(entries, _) => entries.iter().any(|(key, value)| {
            expr_mutates_identifier(key, name) || expr_mutates_identifier(value, name)
        }),
        HirExpr::Construct(_, fields, _) => fields
            .iter()
            .any(|(_, value)| expr_mutates_identifier(value, name)),
        HirExpr::If(condition, then_value, else_value, _) => {
            expr_mutates_identifier(condition, name)
                || expr_mutates_identifier(then_value, name)
                || expr_mutates_identifier(else_value, name)
        }
        HirExpr::OrElse(left, right, _) => {
            expr_mutates_identifier(left, name) || expr_mutates_identifier(right, name)
        }
        HirExpr::Fn(_) | HirExpr::Literal(..) | HirExpr::Identifier(..) => false,
    }
}

/// The concrete kinds an expression can hold, as far as the source proves.
///
/// An empty result means unknown: the caller must then not refuse, because a
/// kind the backend cannot see is not evidence of a contract violation.
fn static_expr_kinds(expr: &HirExpr, env: &HashMap<String, Vec<LocalKind>>) -> Vec<LocalKind> {
    match expr {
        HirExpr::Literal(literal, _) => match literal {
            Literal::Int(_) => vec![LocalKind::Int],
            Literal::Float(_) => vec![LocalKind::Float],
            Literal::Bool(_) => vec![LocalKind::Bool],
            Literal::String(..) => vec![LocalKind::String],
            Literal::None => vec![LocalKind::None],
        },
        HirExpr::Identifier(name, _) => env.get(name).cloned().unwrap_or_default(),
        HirExpr::List(..) => vec![LocalKind::List(Box::new(LocalKind::Unknown))],
        HirExpr::Dict(..) => vec![LocalKind::Dict(
            Box::new(LocalKind::Unknown),
            Box::new(LocalKind::Unknown),
        )],
        HirExpr::Construct(name, _, _) => vec![LocalKind::Struct(name.clone())],
        HirExpr::Unary(UnaryOp::Not, _, _) => vec![LocalKind::Bool],
        HirExpr::Unary(_, inner, _) => static_expr_kinds(inner, env),
        _ => Vec::new(),
    }
}

/// Whether a possible kind is compatible with a written return contract.
///
/// Unknown kinds always pass: refusing one would reject programs that are valid
/// at runtime, which is worse than the remaining dynamic check the VM performs.
fn return_contract_holds(annotation: &aipo_ast::TypeAnnotation, kinds: &[LocalKind]) -> bool {
    kinds.iter().all(|kind| {
        if annotation.is_nullable && matches!(kind, LocalKind::None) {
            return true;
        }
        match (kind, annotation.name.as_str()) {
            (LocalKind::Unknown | LocalKind::Nullable(_), _) | (LocalKind::None, _) => true,
            (kind, "Int") => matches!(kind, LocalKind::Int),
            (kind, "Float") => matches!(kind, LocalKind::Float),
            (kind, "Bool") => matches!(kind, LocalKind::Bool),
            (kind, "String") => matches!(kind, LocalKind::String),
            (kind, "Bytes") => matches!(kind, LocalKind::Bytes),
            (kind, "List") => matches!(kind, LocalKind::List(_)),
            (kind, "Dict") => matches!(kind, LocalKind::Dict(..)),
            (kind, "Range") => matches!(kind, LocalKind::Range),
            (kind, "Task") => matches!(kind, LocalKind::Task),
            (LocalKind::Struct(actual), nominal) => {
                actual == nominal
                    || actual
                        .split_once('.')
                        .is_some_and(|(parent, _)| parent == nominal)
            }
            // A non-struct may still satisfy a nominal contract through runtime
            // dispatch, so the backend does not claim a violation it cannot prove.
            _ => true,
        }
    })
}

/// Refuses a `return` of a local whose possible kinds contradict the written
/// return contract.
///
/// Wasm carries no runtime tags, so the VM's return-boundary check has no
/// counterpart here. What the source *does* prove is enough for the direct case:
/// a local that can hold a `String` cannot be returned as `Int`. The walk keeps
/// one kind set per local and unions them at branches, so a value overwritten in
/// straight line stays precise; a local assigned inside a loop is dropped,
/// because the loop may not run and refusal would then reject a valid program.
fn refuse_return_contract_violations(program: &HirProgram) -> Result<(), WasmCompileError> {
    let mut functions: Vec<&HirFunctionDecl> = Vec::new();
    for item in &program.items {
        match item {
            HirItem::Fn(decl) => functions.push(decl),
            HirItem::Impl(imp) => {
                functions.extend(imp.methods.iter());
                functions.extend(imp.init.iter());
                functions.extend(imp.invariant.iter());
            }
            _ => {}
        }
    }
    for function in functions {
        let Some(annotation) = &function.return_type else {
            continue;
        };
        check_return_contract(&function.body, annotation, &mut HashMap::new())?;
    }
    Ok(())
}

fn check_return_contract(
    stmts: &[HirStmt],
    annotation: &aipo_ast::TypeAnnotation,
    env: &mut HashMap<String, Vec<LocalKind>>,
) -> Result<(), WasmCompileError> {
    for stmt in stmts {
        match stmt {
            HirStmt::Let(name, expr, _) | HirStmt::Var(name, expr, _) => {
                let kinds = static_expr_kinds(expr, env);
                if kinds.is_empty() {
                    env.remove(name);
                } else {
                    env.insert(name.clone(), kinds);
                }
            }
            HirStmt::Assign(HirExpr::Identifier(name, _), expr, _) => {
                let kinds = static_expr_kinds(expr, env);
                if kinds.is_empty() {
                    env.remove(name);
                } else {
                    env.insert(name.clone(), kinds);
                }
            }
            HirStmt::Return(Some(HirExpr::Identifier(name, _)), span) => {
                if let Some(kinds) = env.get(name)
                    && !return_contract_holds(annotation, kinds)
                {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: format!(
                            "return contract violation: `{name}` can hold {} but the function returns `{}`",
                            kinds
                                .iter()
                                .map(kind_label)
                                .collect::<Vec<_>>()
                                .join(" or "),
                            annotation.name
                        ),
                        span: *span,
                    });
                }
            }
            HirStmt::If(s) => {
                let mut then_env = env.clone();
                check_return_contract(&s.then_branch, annotation, &mut then_env)?;
                let mut else_env = env.clone();
                for (_, branch) in &s.elif_branches {
                    check_return_contract(branch, annotation, &mut else_env)?;
                }
                if let Some(branch) = &s.else_branch {
                    check_return_contract(branch, annotation, &mut else_env)?;
                }
                merge_kind_env(env, &then_env, &else_env);
            }
            HirStmt::Match(s) => {
                let mut merged = env.clone();
                for arm in &s.when_arms {
                    let mut arm_env = env.clone();
                    check_return_contract(&arm.body, annotation, &mut arm_env)?;
                    let snapshot = merged.clone();
                    merge_kind_env(&mut merged, &snapshot, &arm_env);
                }
                if let Some(arm) = &s.else_arm {
                    let mut arm_env = env.clone();
                    check_return_contract(arm, annotation, &mut arm_env)?;
                    let snapshot = merged.clone();
                    merge_kind_env(&mut merged, &snapshot, &arm_env);
                }
                *env = merged;
            }
            HirStmt::Attempt(attempt) => {
                let mut body_env = env.clone();
                check_return_contract(&attempt.body, annotation, &mut body_env)?;
                let mut handler_env = env.clone();
                check_return_contract(&attempt.handler, annotation, &mut handler_env)?;
                merge_kind_env(env, &body_env, &handler_env);
            }
            HirStmt::AwaitDo(body, _) => {
                check_return_contract(body, annotation, env)?;
            }
            // A loop may run zero times and a nested function runs elsewhere, so
            // its assignments cannot prove a fault at this return site.
            HirStmt::Loop(body, _)
            | HirStmt::While(_, body, _)
            | HirStmt::Repeat(_, _, body, _)
            | HirStmt::Each(_, _, body, _) => {
                let mut assigned = HashSet::new();
                collect_assigned_names(body, &mut assigned);
                for name in assigned {
                    env.remove(&name);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Unions the possible kinds of every local across two branches.
fn merge_kind_env(
    target: &mut HashMap<String, Vec<LocalKind>>,
    left: &HashMap<String, Vec<LocalKind>>,
    right: &HashMap<String, Vec<LocalKind>>,
) {
    // Only names that already existed before the branch are merged: a binding
    // declared inside one arm is scoped to it and must not leak a kind into the
    // code after the branch.
    let names: Vec<String> = target.keys().cloned().collect();
    for name in names {
        let mut kinds = Vec::new();
        for source in [left, right] {
            if let Some(found) = source.get(&name) {
                for kind in found {
                    if !kinds.contains(kind) {
                        kinds.push(kind.clone());
                    }
                }
            }
        }
        if kinds.is_empty() {
            target.remove(&name);
        } else {
            target.insert(name, kinds);
        }
    }
}

fn collect_assigned_names(stmts: &[HirStmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            HirStmt::Let(name, ..) | HirStmt::Var(name, ..) => {
                out.insert(name.clone());
            }
            HirStmt::Assign(HirExpr::Identifier(name, _), _, _) => {
                out.insert(name.clone());
            }
            HirStmt::If(s) => {
                collect_assigned_names(&s.then_branch, out);
                for (_, branch) in &s.elif_branches {
                    collect_assigned_names(branch, out);
                }
                if let Some(branch) = &s.else_branch {
                    collect_assigned_names(branch, out);
                }
            }
            HirStmt::Match(s) => {
                for arm in &s.when_arms {
                    collect_assigned_names(&arm.body, out);
                }
                if let Some(arm) = &s.else_arm {
                    collect_assigned_names(arm, out);
                }
            }
            HirStmt::Loop(body, _)
            | HirStmt::While(_, body, _)
            | HirStmt::Repeat(_, _, body, _)
            | HirStmt::Each(_, _, body, _)
            | HirStmt::AwaitDo(body, _) => collect_assigned_names(body, out),
            HirStmt::Attempt(attempt) => {
                collect_assigned_names(&attempt.body, out);
                collect_assigned_names(&attempt.handler, out);
            }
            _ => {}
        }
    }
}

/// Number of arguments a caller passes, which excludes the receiver.
fn caller_visible_arity(params: &[HirParam]) -> usize {
    params.iter().filter(|param| !param.is_self).count()
}

/// Whether a declared struct exposes every operation an interface requires.
///
/// The runtime resolves operations by name and arity; a struct's come from its
/// `impl` block and from `Type::[fn]` bindings, so those are the only sources
/// that can satisfy the contract here.
fn satisfies_interface(functions: &FunctionTable, actual: &str, interface: &str) -> bool {
    let Some(required) = functions.interfaces.get(interface) else {
        return true;
    };
    let provided = functions.type_operations.get(actual);
    required.iter().all(|(name, arity)| {
        provided.is_some_and(|operations| {
            operations
                .iter()
                .any(|(operation, operation_arity)| operation == name && operation_arity == arity)
        })
    })
}

/// Names a [`LocalKind`] the way a fault message reads.
fn kind_label(kind: &LocalKind) -> &'static str {
    match kind {
        LocalKind::Int => "Int",
        LocalKind::Float => "Float",
        LocalKind::Bool => "Bool",
        LocalKind::String => "String",
        LocalKind::Bytes => "Bytes",
        LocalKind::List(_) => "List",
        LocalKind::Dict(..) => "Dict",
        LocalKind::Range => "Range",
        LocalKind::Task => "Task",
        LocalKind::Struct(_) => "Struct",
        LocalKind::Fn(_) => "Function",
        _ => "a value",
    }
}

fn collect_declared_vars(stmts: &[HirStmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            HirStmt::Let(name, _, _) | HirStmt::Var(name, _, _) => {
                out.insert(name.clone());
            }
            HirStmt::FnDecl(decl) => {
                out.insert(decl.name.clone());
                for param in &decl.params {
                    out.insert(param.name.clone());
                }
                collect_declared_vars(&decl.body, out);
            }
            HirStmt::If(if_stmt) => {
                collect_declared_vars(&if_stmt.then_branch, out);
                if let Some(e) = &if_stmt.else_branch {
                    collect_declared_vars(e, out);
                }
            }
            HirStmt::Repeat(_, _, body, _) => collect_declared_vars(body, out),
            HirStmt::Each(vars, _, body, _) => {
                for v in vars {
                    out.insert(v.clone());
                }
                collect_declared_vars(body, out);
            }
            HirStmt::Attempt(a) => {
                collect_declared_vars(&a.body, out);
                collect_declared_vars(&a.handler, out);
            }
            HirStmt::Match(m) => {
                for arm in &m.when_arms {
                    collect_declared_vars(&arm.body, out);
                }
                if let Some(e) = &m.else_arm {
                    collect_declared_vars(e, out);
                }
            }
            HirStmt::AwaitDo(s, _) => collect_declared_vars(s, out),
            _ => {}
        }
    }
}

/// Describes the byte layout of a struct in linear memory.
#[derive(Debug, Clone)]
pub(super) struct StructLayout {
    pub(super) size: u32,
    pub(super) fields: HashMap<String, (u32, WasmType)>,
    /// Fields marked `fixed`: canon makes them part of the type's identity, so a
    /// `with` update may not replace them.
    pub(super) fixed: HashSet<String>,
    /// Semantic kind per field.
    ///
    /// The storage type cannot tell a `String` from a `List`: both are an `i32`
    /// handle. A field read needs to know which, or it prints the pointer.
    pub(super) field_kinds: HashMap<String, LocalKind>,
}

/// Helper containing function indices of built-in host I/O functions.
#[derive(Debug, Clone, Copy)]
pub struct HostIoHelpers {
    /// Function index for `aipo_host.print_int`.
    pub print_int_idx: u32,
    /// Function index for `aipo_host.print_float`.
    pub print_float_idx: u32,
    /// Function index for `aipo_host.print_str`.
    pub print_str_idx: u32,
    /// Function index for `aipo_host.print_bool`.
    pub print_bool_idx: u32,
    /// Function index for `aipo_host.println`.
    pub println_idx: u32,
}

/// Function indices of the host clock imports (`aipo_host.now_seconds`,
/// `aipo_host.monotonic_seconds`).
#[derive(Debug, Clone, Copy)]
struct HostClockHelpers {
    now_idx: u32,
    monotonic_idx: u32,
}

/// Helper containing global indices used by the hybrid `Failure` model.
///
/// A `Failure` never changes the static type of an expression: functions keep
/// returning their declared scalar. Instead a pending failure is recorded in a
/// module-level status flag together with the message pointer, and the statement
/// boundary propagates it exactly like the stack VM's `CheckFailure`.
#[derive(Debug, Clone, Copy)]
pub(super) struct FailureGlobals {
    /// `i32`: 0 when no failure is pending, 1 otherwise.
    status_idx: u32,
    /// `i32`: pointer into the static string pool holding the failure message.
    message_idx: u32,
}

/// Helper containing function indices of built-in async runtime functions and host I/O helpers.
#[derive(Debug, Clone, Copy)]
struct AsyncHelpers {
    task_create_idx: u32,
    await_idx: u32,
    host_io: Option<HostIoHelpers>,
    host_clock: Option<HostClockHelpers>,
    /// Failure status/message globals implementing the hybrid failure model.
    fail_globals: FailureGlobals,
    /// Result type of the function currently being compiled.
    ///
    /// A failure that propagates out of the body must leave a value of this type
    /// on the stack, so an expression-level `?` cannot emit a bare `return`.
    function_return: Option<WasmType>,
    /// Globals holding the provisional-mutation journal: the instance, the value
    /// it had before the write, the field offset, and a flag saying an entry is
    /// live.
    journal: JournalGlobals,
    /// Second journal slot, for an operation that mutates two instances.
    journal2: JournalGlobals,
    /// Set while compiling the `invariant()` predicate, which must not re-enter
    /// itself through a boundary check.
    suppress_boundary: bool,
    /// Set while compiling `Type.init`, whose writes are part of construction.
    constructing_type: bool,
    /// The global a closure environment pointer travels in.
    ///
    /// A closure body is a separate frame, so the cells it reads come from the
    /// creation site. The pointer rides a module global saved and restored around
    /// each indirect call.
    env_global: u32,
    /// Default-generator globals for `random.seed` and friends.
    rng_seed: u32,
    rng_step: u32,
    /// Address of the shared sixteen-byte JSON `none` node.
    json_none_ptr: i32,
    /// Cycle-guard globals for the json.stringify conversion.
    json_active_set: u32,
    json_active_depth: u32,
}

/// Globals of the provisional-mutation journal.
#[derive(Debug, Clone, Copy)]
struct JournalGlobals {
    instance: u32,
    value: u32,
    offset: u32,
    live: u32,
}

/// Collects `name[key] = value` at any depth, keyed by the dictionary's name.
///
/// A write inside `each`/`if`/`while` names the dictionary's element kind just as
/// a top-level one does, and the classification pass needs to see it.
fn collect_index_writes<'a>(
    statements: &'a [HirStmt],
    out: &mut HashMap<String, Vec<&'a HirExpr>>,
) {
    for statement in statements {
        match statement {
            HirStmt::Assign(HirExpr::Index(base, _, _), value, _) => {
                if let HirExpr::Identifier(name, _) = &**base {
                    let witness = match value {
                        HirExpr::Binary(BinaryOp::Add, _, right, _) => &**right,
                        other => other,
                    };
                    out.entry(name.clone()).or_default().push(witness);
                }
            }
            HirStmt::If(s) => {
                collect_index_writes(&s.then_branch, out);
                for (_, body) in &s.elif_branches {
                    collect_index_writes(body, out);
                }
                if let Some(body) = &s.else_branch {
                    collect_index_writes(body, out);
                }
            }
            HirStmt::While(_, body, _)
            | HirStmt::Loop(body, _)
            | HirStmt::Repeat(_, _, body, _)
            | HirStmt::Each(_, _, body, _)
            | HirStmt::AwaitDo(body, _) => collect_index_writes(body, out),
            HirStmt::Attempt(a) => {
                collect_index_writes(&a.body, out);
                collect_index_writes(&a.handler, out);
            }
            HirStmt::Match(m) => {
                for arm in &m.when_arms {
                    collect_index_writes(&arm.body, out);
                }
                if let Some(body) = &m.else_arm {
                    collect_index_writes(body, out);
                }
            }
            HirStmt::FnDecl(d) => collect_index_writes(&d.body, out),
            _ => {}
        }
    }
}

/// Refines each module dictionary from the writes that name its element kind.
///
/// `var r = {}` states nothing, and `r["items"] = r["items"] + [row]` states the
/// element kind only on its right-hand side. The refinement is idempotent, so the
/// classification loop can run it before every statement.
fn refine_module_dict_kinds(
    statements: &[HirStmt],
    module_env: &mut HashMap<String, LocalKind>,
    functions: &FunctionTable,
    anon_map: &HashMap<SourceSpan, String>,
) {
    let mut writes: HashMap<String, Vec<&HirExpr>> = HashMap::new();
    collect_index_writes(statements, &mut writes);
    let env: HashMap<String, (u32, WasmType, LocalKind)> = module_env
        .iter()
        .map(|(binding, kind)| {
            let ty = match kind {
                LocalKind::Float => WasmType::F64,
                LocalKind::Int => WasmType::I64,
                _ => WasmType::I32,
            };
            (binding.clone(), (0, ty, kind.clone()))
        })
        .collect();
    for (name, witnesses) in &writes {
        let Some(LocalKind::Dict(key, existing)) = module_env.get(name).cloned() else {
            continue;
        };
        if !matches!(*existing, LocalKind::Unknown) {
            continue;
        }
        let observed = witnesses
            .iter()
            .filter_map(|witness| {
                match infer_expr_kind(witness, &env, functions, &HashMap::new(), anon_map) {
                    LocalKind::List(e) if !matches!(*e, LocalKind::Unknown) => {
                        Some(LocalKind::List(e))
                    }
                    LocalKind::Dict(k, v) if !matches!(*v, LocalKind::Unknown) => {
                        Some(LocalKind::Dict(k, v))
                    }
                    LocalKind::String | LocalKind::Int | LocalKind::Float | LocalKind::Bool => {
                        Some(infer_expr_kind(
                            witness,
                            &env,
                            functions,
                            &HashMap::new(),
                            anon_map,
                        ))
                    }
                    _ => None,
                }
            })
            .next();
        if let Some(observed) = observed {
            module_env.insert(name.clone(), LocalKind::Dict(key, Box::new(observed)));
        }
    }
}

/// Compiles an `HirProgram` into a standard WebAssembly binary module (`.wasm`).
///
/// Functions declared in the program are compiled into Wasm functions and exported
/// under their declared names. Any top-level statements are compiled and exported
/// under the entrypoint symbol `__top_level__`.
///
/// # Errors
///
/// Returns a [`WasmCompileError`] if an unsupported language construct, unknown variable,
/// or type mismatch is encountered.
pub fn compile_hir(program: &HirProgram) -> Result<Vec<u8>, WasmCompileError> {
    refuse_mutation_during_iteration(program)?;
    refuse_return_contract_violations(program)?;
    let mut emitter = WasmEmitter::new();
    let mut functions = FunctionTable::new(program);
    let mut structs = HashMap::new();

    // Pass 0: Collect Struct and Enum definitions and compute layouts
    for item in &program.items {
        match item {
            HirItem::Struct(decl) => {
                register_struct_layout(decl, &mut structs);
            }
            HirItem::Enum(decl) => {
                for v in &decl.variants {
                    let full_name = format!("{}.{}", decl.name, v.name);
                    let mut fields = HashMap::new();
                    match &v.payload {
                        aipo_hir::HirEnumVariantPayload::Unit => {
                            structs.insert(
                                full_name,
                                StructLayout {
                                    size: 8,
                                    fields,
                                    fixed: HashSet::new(),
                                    field_kinds: HashMap::new(),
                                },
                            );
                        }
                        aipo_hir::HirEnumVariantPayload::Tuple(t_fields) => {
                            for (idx, f) in t_fields.iter().enumerate() {
                                let f_name = f.name.clone().unwrap_or_else(|| idx.to_string());
                                let offset = 8 + (idx as u32) * 8;
                                fields.insert(f_name, (offset, WasmType::I64));
                            }
                            let size = 8 + (t_fields.len() as u32) * 8;
                            structs.insert(
                                full_name,
                                StructLayout {
                                    size,
                                    fields,
                                    fixed: HashSet::new(),
                                    field_kinds: HashMap::new(),
                                },
                            );
                        }
                        aipo_hir::HirEnumVariantPayload::Struct(s_fields) => {
                            for (idx, f) in s_fields.iter().enumerate() {
                                let offset = 8 + (idx as u32) * 8;
                                fields.insert(f.name.clone(), (offset, WasmType::I64));
                            }
                            let size = 8 + (s_fields.len() as u32) * 8;
                            structs.insert(
                                full_name,
                                StructLayout {
                                    size,
                                    fields,
                                    fixed: HashSet::new(),
                                    field_kinds: HashMap::new(),
                                },
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Field representations may also be witnessed by a constructor argument that
    // is a function parameter (`Entry{label = suffix}`). The parameter hints are
    // available before the layouts are final, so refine with them, then recompute
    // the hints against the refined layouts.
    let provisional_hints = collect_param_hints(program, &structs);
    refine_struct_layouts(program, &mut structs, &provisional_hints);

    // Field kinds, resolved now that every layout exists: a field read reports the
    // kind, and `String`/`List` share one storage type, so the layout alone cannot
    // answer it.
    for item in &program.items {
        if let HirItem::Struct(decl) = item {
            for field in &decl.fields {
                let kind = match &field.type_annotation {
                    Some(annotation) => annotated_kind(Some(annotation), &structs),
                    None => match &field.default {
                        Some(HirExpr::Literal(Literal::String(..), _)) => LocalKind::String,
                        Some(HirExpr::Literal(Literal::Bool(..), _)) => LocalKind::Bool,
                        Some(HirExpr::Literal(Literal::Float(..), _)) => LocalKind::Float,
                        // An unannotated field with no default is the plain
                        // `struct Point { x y }` shape, which holds an integer.
                        _ => LocalKind::Int,
                    },
                };
                // What a constructor witnessed wins over the guess: `T{items = []}`
                // states the field holds a List, and the annotation (absent here) says
                // nothing.
                let witnessed = structs
                    .get(&decl.name)
                    .and_then(|layout| layout.field_kinds.get(&field.name))
                    .filter(|kind| !matches!(kind, LocalKind::Unknown))
                    .cloned();
                let kind = witnessed.unwrap_or(kind);
                if !matches!(kind, LocalKind::Unknown) {
                    functions
                        .field_kinds
                        .insert(field.name.clone(), (decl.name.clone(), kind));
                }
                if let Some(default) = &field.default {
                    functions
                        .field_defaults
                        .insert(format!("{}.{}", decl.name, field.name), default.clone());
                }
            }
        }
    }

    // Pass 0.2: Collect anonymous functions and assign synthetic names
    let mut anon_map = HashMap::new();
    let mut anon_decls = Vec::new();
    collect_anon_functions(program, &mut anon_map, &mut anon_decls);

    let mut func_decls: Vec<HirFunctionDecl> = Vec::new();
    let mut async_wrappers: Vec<(String, String, Vec<HirParam>)> = Vec::new();
    for item in &program.items {
        match item {
            HirItem::Fn(func) => {
                if func.is_async {
                    let inner_body_name = format!("__async_body_{}", func.name);
                    func_decls.push(HirFunctionDecl {
                        directives: func.directives.clone(),
                        name: inner_body_name.clone(),
                        is_async: false,
                        params: func.params.clone(),
                        return_type: func.return_type.clone(),
                        body: func.body.clone(),
                        span: func.span,
                    });
                    async_wrappers.push((func.name.clone(), inner_body_name, func.params.clone()));
                } else {
                    func_decls.push(func.clone());
                }
            }
            HirItem::Impl(imp) => {
                // `invariant()` is a read-only predicate over `self`, compiled as a
                // function returning Bool so construction can call it and trap on a
                // violation.
                if let Some(inv) = &imp.invariant {
                    func_decls.push(HirFunctionDecl {
                        directives: inv.directives.clone(),
                        name: format!("{}.invariant", imp.target),
                        is_async: false,
                        params: vec![HirParam {
                            name: "self".to_string(),
                            is_mut: false,
                            is_self: true,
                            type_annotation: None,
                            default: None,
                            span: inv.span,
                        }],
                        return_type: Some(aipo_ast::TypeAnnotation {
                            name: "Bool".to_string(),
                            is_nullable: false,
                            span: inv.span,
                        }),
                        body: inv.body.clone(),
                        span: inv.span,
                    });
                }
                if let Some(init) = &imp.init {
                    let full_name = format!("{}.init", imp.target);
                    let mut params = init.params.clone();
                    if !params
                        .first()
                        .is_some_and(|p| p.is_self || p.name == "self")
                    {
                        params.insert(
                            0,
                            HirParam {
                                name: "self".to_string(),
                                is_mut: true,
                                is_self: true,
                                type_annotation: None,
                                default: None,
                                span: init.span,
                            },
                        );
                    }
                    func_decls.push(HirFunctionDecl {
                        directives: init.directives.clone(),
                        name: full_name,
                        is_async: false,
                        params,
                        return_type: init.return_type.clone(),
                        body: init.body.clone(),
                        span: init.span,
                    });
                }
                for method in &imp.methods {
                    let full_name = format!("{}.{}", imp.target, method.name);
                    let mut params = method.params.clone();
                    if !params
                        .first()
                        .is_some_and(|p| p.is_self || p.name == "self")
                    {
                        params.insert(
                            0,
                            HirParam {
                                name: "self".to_string(),
                                is_mut: false,
                                is_self: true,
                                type_annotation: None,
                                default: None,
                                span: method.span,
                            },
                        );
                    }
                    if method.is_async {
                        let inner_body_name = format!("__async_body_{}", full_name);
                        func_decls.push(HirFunctionDecl {
                            directives: method.directives.clone(),
                            name: inner_body_name.clone(),
                            is_async: false,
                            params: params.clone(),
                            return_type: method.return_type.clone(),
                            body: method.body.clone(),
                            span: method.span,
                        });
                        async_wrappers.push((full_name, inner_body_name, params));
                    } else {
                        func_decls.push(HirFunctionDecl {
                            directives: method.directives.clone(),
                            name: full_name,
                            is_async: false,
                            params,
                            return_type: method.return_type.clone(),
                            body: method.body.clone(),
                            span: method.span,
                        });
                    }
                }
            }
            HirItem::Batch(binding) => {
                for function_name in &binding.functions {
                    if let Some(source) = program.items.iter().find_map(|it| match it {
                        HirItem::Fn(f) if &f.name == function_name => Some(f),
                        _ => None,
                    }) && source.params.first().is_some_and(|p| p.is_self)
                    {
                        let full_name = format!("{}.{}", binding.target, function_name);
                        func_decls.push(HirFunctionDecl {
                            directives: source.directives.clone(),
                            name: full_name,
                            is_async: source.is_async,
                            params: source.params.clone(),
                            return_type: source.return_type.clone(),
                            body: source.body.clone(),
                            span: source.span,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    // An anonymous `async fn` needs the same call protocol as a named one: the
    // value a binding holds must spawn a task, not run the body inline.
    func_decls.extend(anon_decls.into_iter().map(|decl| {
        if decl.is_async {
            let inner_body_name = format!("__async_body_{}", decl.name);
            async_wrappers.push((
                decl.name.clone(),
                inner_body_name.clone(),
                decl.params.clone(),
            ));
            HirFunctionDecl {
                name: inner_body_name,
                is_async: false,
                ..decl
            }
        } else {
            decl
        }
    }));

    // Pass 0.5: Linear Memory and Static String Pool
    emitter.enable_memory(1, None);
    emitter.export_memory("memory");

    let mut static_strings = HashMap::new();
    let mut data_segments = Vec::new();
    let mut next_static_offset = 1024i32;

    collect_program_strings(
        program,
        &func_decls,
        &mut static_strings,
        &mut data_segments,
        &mut next_static_offset,
    );

    // A type with an `invariant()` names itself in the violation message, so its
    // name needs a pool entry even though no literal in the program spells it.
    for item in &program.items {
        if let HirItem::Impl(imp) = item
            && imp.invariant.is_some()
        {
            add_static_string(
                &imp.target,
                &mut static_strings,
                &mut data_segments,
                &mut next_static_offset,
            );
        }
    }

    // `Int(text)` reports the same wording the VM uses, which quotes the offending
    // text. The two fragments are interned here because they belong to the helper
    // rather than to any expression in the program.
    //
    // The empty string is interned too: the accumulator of `join`/`format` starts
    // from a real zero-length string. Seeding with pointer 0 would read whatever
    // occupies linear-memory offset 0 as a length, which is how `join` used to
    // prepend stray bytes taken from unrelated data.
    for text in [
        "",
        INT_PARSE_PREFIX,
        "\"",
        "..",
        "math.clamp bounds are inverted: ",
        " > ",
        SQRT_NEGATIVE_MESSAGE,
        BYTE_RANGE_MESSAGE,
        INVARIANT_PREFIX,
        INVARIANT_SUFFIX,
        "<bytes>",
        "[TRACE] ",
        "[DEBUG] ",
        "[INFO] ",
        "[WARNING] ",
        "[ERROR] ",
        " ",
        "{",
        "}",
        ".",
        "/",
        crate::binary::INTEGER_PREFIX,
        crate::binary::UNSIGNED_PREFIX,
        crate::binary::SAFE_SUFFIX,
        crate::binary::VALUE_PREFIX,
        crate::binary::VARINT_PREFIX,
        crate::binary::VARINT_EXCEEDS_SUFFIX,
        crate::binary::VARINT_NEGATIVE_SUFFIX,
        crate::binary::VARINT_OVERFLOW,
        crate::binary::VARINT_UNEXPECTED_END,
        " out of range for i8 (-128..=127)",
        " out of range for u8 (0..=255)",
        " out of range for i16",
        " out of range for u16 (0..=65535)",
        " out of range for i32",
        " out of range for u32",
        " must be non-negative for u64",
        "seed",
        "step",
        crate::random::RNG_PRINT_PREFIX,
        crate::random::RNG_PRINT_MID,
        "}",
        crate::random::INT_RANGE_MESSAGE,
        crate::random::CHOICE_EMPTY_MESSAGE,
        crate::url::ERR_EMPTY,
        crate::url::ERR_NO_SCHEME,
        crate::url::ERR_EMPTY_SCHEME,
        crate::url::ERR_SCHEME_START,
        crate::url::ERR_SCHEME_CHAR,
        crate::url::ERR_SPECIAL_PREFIX,
        crate::url::ERR_SPECIAL_SUFFIX,
        crate::url::ERR_IPV6,
        crate::url::ERR_PORT_PREFIX,
        crate::url::ERR_PORT_SUFFIX,
        crate::url::ERR_NO_HOST,
        "http",
        "https",
        "ws",
        "wss",
        "ftp",
        "file",
        "80",
        "443",
        "21",
        "//",
        "@",
        "null",
        ":",
        "href",
        "origin",
        "protocol",
        "username",
        "password",
        "host",
        "hostname",
        "port",
        "pathname",
        "search",
        "hash",
        crate::encoding::INVALID_UTF8_PREFIX,
        crate::encoding::UTF8_SEQUENCE_PREFIX,
        crate::encoding::UTF8_SEQUENCE_SUFFIX,
        crate::encoding::UTF8_INCOMPLETE_PREFIX,
        crate::encoding::UTF8_NOT_VALID,
        crate::encoding::BASE64_PADDING,
        crate::encoding::BASE64_CHARACTER,
        crate::encoding::BASE64_BITS,
        crate::encoding::HEX_ODD_LENGTH,
        crate::encoding::HEX_NON_DIGIT,
        crate::json::PARSE_PREFIX,
        crate::json::AT_LINE,
        crate::json::COLUMN,
        crate::json::EOF_VALUE,
        crate::json::EOF_OBJECT,
        crate::json::EOF_LIST,
        crate::json::EOF_STRING,
        crate::json::EXPECTED_VALUE,
        crate::json::EXPECTED_IDENT,
        crate::json::EXPECTED_COLON,
        crate::json::EXPECTED_COMMA_OR_BRACE,
        crate::json::EXPECTED_COMMA_OR_BRACKET,
        crate::json::KEY_STRING,
        crate::json::TRAILING_COMMA,
        crate::json::TRAILING_CHARS,
        crate::json::INVALID_NUMBER,
        crate::json::INVALID_ESCAPE,
        crate::json::CONTROL_CHAR,
        crate::json::HEX_END,
        crate::json::LONE_SURROGATE,
        crate::json::DUP_PREFIX,
        crate::json::DUP_SUFFIX,
        crate::json::STRINGIFY_PREFIX,
        crate::json::NONFINITE_MESSAGE,
        crate::json::PARSE_NONFINITE_MESSAGE,
        crate::json::CYCLE_MESSAGE,
        crate::json::KEYS_PREFIX,
        crate::json::NOT_SERIALIZABLE_SUFFIX,
        "null",
        "[",
        "]",
        "#{",
        ", ",
        ",\n",
        ": ",
        "}",
        "[]",
        "{}",
        "  ",
        "\n",
        "{",
        "Int",
        "Float",
        "Bool",
        "String",
        "Bytes",
        "Range",
        "Task",
        "List",
        "Dict",
        "Function",
    ] {
        add_static_string(
            text,
            &mut static_strings,
            &mut data_segments,
            &mut next_static_offset,
        );
    }

    // The Unicode tables sit in static memory beside the string pool. They are
    // emitted before the heap pointer is fixed, because the allocator must start
    // above them.
    let (unicode_tables, next_static_offset) =
        crate::unicode::embed(&mut emitter, next_static_offset);

    // The base64 alphabets and decode table live beside the Unicode tables, for
    // the same reason: the allocator has to start above every static byte.
    let (encoding_tables, mut next_static_offset) =
        crate::encoding::embed_tables(&mut emitter, next_static_offset);

    // The shared JSON `none` node: sixteen zero bytes (tag 0, payload 0),
    // answered directly for every JSON null.
    let json_none_ptr = (next_static_offset + 7) & !7;
    emitter.add_data_segment(0, json_none_ptr, vec![0u8; 16]);
    next_static_offset = json_none_ptr + 16;

    for (offset, bytes) in data_segments {
        emitter.add_data_segment(0, offset, bytes);
    }

    // Global 0: Dynamic Heap Pointer (`__aipo_heap_ptr`)
    let heap_start = next_static_offset;

    // Data segments are applied at instantiation, before the allocator can grow
    // anything, so the initial memory has to cover the whole static region. One
    // spare page keeps the first allocation off the growth path.
    emitter.enable_memory((u64::from(heap_start as u32) / 65_536) + 1, None);

    emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(heap_start),
    );

    // Global 1: Virtual Time in milliseconds (`__aipo_virtual_time`)
    let virtual_time_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    emitter.export_global("__aipo_virtual_time", virtual_time_idx);

    // Global 2: Failure status flag (`__aipo_failure_status`)
    let failure_status_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_failure_status", failure_status_idx);

    // Global 3: Failure message pointer (`__aipo_failure_msg`)
    let failure_msg_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_failure_msg", failure_msg_idx);

    let failure_globals = FailureGlobals {
        status_idx: failure_status_idx,
        message_idx: failure_msg_idx,
    };

    // Global 4: Closure environment pointer (`__aipo_env`).
    //
    // A closure value carries its environment, and the body reads it from here:
    // every `call_indirect` saves the caller's pointer, installs the callee's, and
    // restores it afterwards, so one global serves arbitrarily nested closures.
    let env_global = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );

    // Global 5: Panic code (`__aipo_panic_code`).
    //
    // A trap cannot carry a value, so the site records which language fault it
    // represents before trapping and the host turns it back into a diagnostic.
    // Keep this index in step with `runtime::PANIC_GLOBAL`.
    let panic_global_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_panic_code", panic_global_idx);

    // Default-generator state for `random.seed`/`random.int`/…: the pair the
    // VM keeps in its process-wide SplitMix64 state.
    let rng_seed_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    emitter.export_global("__aipo_rng_seed", rng_seed_idx);
    let rng_step_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    emitter.export_global("__aipo_rng_step", rng_step_idx);
    // Active-container set for the json.stringify conversion cycle guard.
    let json_active_set_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_json_active_set", json_active_set_idx);
    let json_active_depth_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    emitter.export_global("__aipo_json_active_depth", json_active_depth_idx);

    // Optional Host I/O Imports (Milestone 6 / ADP-013)
    let has_io = scan_program_for_io(program);
    let host_io = if has_io {
        let print_int_ty = emitter.add_type(WasmFnType::new(vec![WasmType::I64], vec![]));
        let print_int_idx = emitter.add_import_func("aipo_host", "print_int", print_int_ty);

        let print_float_ty = emitter.add_type(WasmFnType::new(vec![WasmType::F64], vec![]));
        let print_float_idx = emitter.add_import_func("aipo_host", "print_float", print_float_ty);

        let print_str_ty = emitter.add_type(WasmFnType::new(vec![WasmType::I32], vec![]));
        let print_str_idx = emitter.add_import_func("aipo_host", "print_str", print_str_ty);

        let print_bool_ty = emitter.add_type(WasmFnType::new(vec![WasmType::I32], vec![]));
        let print_bool_idx = emitter.add_import_func("aipo_host", "print_bool", print_bool_ty);

        let println_ty = emitter.add_type(WasmFnType::new(vec![], vec![]));
        let println_idx = emitter.add_import_func("aipo_host", "println", println_ty);

        Some(HostIoHelpers {
            print_int_idx,
            print_float_idx,
            print_str_idx,
            print_bool_idx,
            println_idx,
        })
    } else {
        None
    };

    // Host clock imports. Only a program that reads the clock imports them, so a
    // module with neither I/O nor time still instantiates against an empty linker.
    let host_clock = scan_program_for_clock(program).then(|| {
        let clock_ty = emitter.add_type(WasmFnType::new(vec![], vec![WasmType::F64]));
        let now_idx = emitter.add_import_func("aipo_host", "now_seconds", clock_ty);
        let monotonic_idx = emitter.add_import_func("aipo_host", "monotonic_seconds", clock_ty);
        HostClockHelpers {
            now_idx,
            monotonic_idx,
        }
    });

    // Function 0: Built-in Allocator `__aipo_alloc(size: i32) -> i32`
    let alloc_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let alloc_type_idx = emitter.add_type(alloc_fn_type.clone());
    let alloc_fn = build_allocator_function();
    let alloc_func_idx = emitter.add_function(alloc_type_idx, alloc_fn);
    emitter.export_function("__aipo_alloc", alloc_func_idx);
    functions.insert(
        "__aipo_alloc".to_string(),
        (alloc_func_idx, alloc_type_idx, alloc_fn_type),
    );

    // Unicode helpers. They read the tables embedded above, so they are emitted
    // after the allocator they call and before any string helper that normalizes.
    let unicode_nfc_idx = crate::unicode::register(
        &mut emitter,
        &unicode_tables,
        alloc_func_idx,
        &mut functions,
    );

    // Pre-register standard indirect call signatures for arities 0..=8
    let mut indirect_sigs: HashMap<usize, u32> = HashMap::new();
    for arity in 0..=8 {
        let sig = WasmFnType::new(vec![WasmType::I64; arity], vec![WasmType::I64]);
        let t_idx = emitter.add_type(sig);
        indirect_sigs.insert(arity, t_idx);
    }

    // Callback signature for predicates that return Bool.
    let _callback_bool_type_idx =
        emitter.add_type(WasmFnType::new(vec![WasmType::I64], vec![WasmType::I32]));

    // Built-in Async Runtime Functions (Milestone 5 / ADP-013)
    // Function 1: `__aipo_task_create(fn_table_idx: i32, arg_count: i32, arg0: i64, arg1: i64) -> i32`
    let task_create_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I64, WasmType::I64],
        vec![WasmType::I32],
    );
    let task_create_type_idx = emitter.add_type(task_create_fn_type.clone());
    let task_create_fn = build_task_create_function(alloc_func_idx);
    let task_create_func_idx = emitter.add_function(task_create_type_idx, task_create_fn);
    emitter.export_function("__aipo_task_create", task_create_func_idx);
    functions.insert(
        "__aipo_task_create".to_string(),
        (
            task_create_func_idx,
            task_create_type_idx,
            task_create_fn_type,
        ),
    );

    // Function 2: `__aipo_task_drive(task_ptr: i32) -> i64`
    let task_drive_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let task_drive_type_idx = emitter.add_type(task_drive_fn_type.clone());
    let task_drive_fn =
        build_task_drive_function(indirect_sigs[&0], indirect_sigs[&1], indirect_sigs[&2]);
    let task_drive_func_idx = emitter.add_function(task_drive_type_idx, task_drive_fn);
    emitter.export_function("__aipo_task_drive", task_drive_func_idx);
    functions.insert(
        "__aipo_task_drive".to_string(),
        (task_drive_func_idx, task_drive_type_idx, task_drive_fn_type),
    );

    // Function 3: `__aipo_await(task_ptr: i32) -> i64`
    let await_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let await_type_idx = emitter.add_type(await_fn_type.clone());
    let await_fn = build_await_function(task_drive_func_idx);
    let await_func_idx = emitter.add_function(await_type_idx, await_fn);
    emitter.export_function("__aipo_await", await_func_idx);
    functions.insert(
        "__aipo_await".to_string(),
        (await_func_idx, await_type_idx, await_fn_type),
    );

    // Function 4: `__aipo_task_sleep(duration_ms: i64) -> i64`
    let task_sleep_fn_type = WasmFnType::new(vec![WasmType::I64], vec![WasmType::I64]);
    let task_sleep_type_idx = emitter.add_type(task_sleep_fn_type.clone());
    let task_sleep_fn = build_task_sleep_function();
    let task_sleep_func_idx = emitter.add_function(task_sleep_type_idx, task_sleep_fn);
    emitter.export_function("__aipo_task_sleep", task_sleep_func_idx);
    functions.insert(
        "__aipo_task_sleep".to_string(),
        (task_sleep_func_idx, task_sleep_type_idx, task_sleep_fn_type),
    );

    // Function 5: `__aipo_task_cancel(task_ptr: i32) -> i64`
    let task_cancel_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let task_cancel_type_idx = emitter.add_type(task_cancel_fn_type.clone());
    let task_cancel_fn = build_task_cancel_function();
    let task_cancel_func_idx = emitter.add_function(task_cancel_type_idx, task_cancel_fn);
    emitter.export_function("__aipo_task_cancel", task_cancel_func_idx);
    functions.insert(
        "__aipo_task_cancel".to_string(),
        (
            task_cancel_func_idx,
            task_cancel_type_idx,
            task_cancel_fn_type,
        ),
    );

    // Function 6: `__aipo_range_new(start: i64, end: i64) -> i32`
    let range_new_fn_type =
        WasmFnType::new(vec![WasmType::I64, WasmType::I64], vec![WasmType::I32]);
    let range_new_type_idx = emitter.add_type(range_new_fn_type.clone());
    let range_new_fn = build_range_new_function(alloc_func_idx);
    let range_new_func_idx = emitter.add_function(range_new_type_idx, range_new_fn);
    emitter.export_function("__aipo_range_new", range_new_func_idx);
    functions.insert(
        "__aipo_range_new".to_string(),
        (range_new_func_idx, range_new_type_idx, range_new_fn_type),
    );

    // Function 7: `__aipo_range_len(range_ptr: i32) -> i64`
    let range_len_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let range_len_type_idx = emitter.add_type(range_len_fn_type.clone());
    let range_len_fn = build_range_len_function();
    let range_len_func_idx = emitter.add_function(range_len_type_idx, range_len_fn);
    emitter.export_function("__aipo_range_len", range_len_func_idx);
    functions.insert(
        "__aipo_range_len".to_string(),
        (range_len_func_idx, range_len_type_idx, range_len_fn_type),
    );

    // Function 8: `__aipo_list_new(len: i32) -> i32`
    let list_new_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let list_new_type_idx = emitter.add_type(list_new_fn_type.clone());
    let list_new_fn = build_list_new_function(alloc_func_idx);
    let list_new_func_idx = emitter.add_function(list_new_type_idx, list_new_fn);
    emitter.export_function("__aipo_list_new", list_new_func_idx);
    functions.insert(
        "__aipo_list_new".to_string(),
        (list_new_func_idx, list_new_type_idx, list_new_fn_type),
    );

    // Function 9: `__aipo_list_get(list_ptr: i32, index: i32) -> i64`
    let list_get_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let list_get_type_idx = emitter.add_type(list_get_fn_type.clone());
    let list_get_fn = build_list_get_function();
    let list_get_func_idx = emitter.add_function(list_get_type_idx, list_get_fn);
    emitter.export_function("__aipo_list_get", list_get_func_idx);
    functions.insert(
        "__aipo_list_get".to_string(),
        (list_get_func_idx, list_get_type_idx, list_get_fn_type),
    );

    // Function 10: `__aipo_list_set(list_ptr: i32, index: i32, value: i64) -> i64`
    let list_set_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I64],
        vec![WasmType::I64],
    );
    let list_set_type_idx = emitter.add_type(list_set_fn_type.clone());
    let list_set_fn = build_list_set_function();
    let list_set_func_idx = emitter.add_function(list_set_type_idx, list_set_fn);
    emitter.export_function("__aipo_list_set", list_set_func_idx);
    functions.insert(
        "__aipo_list_set".to_string(),
        (list_set_func_idx, list_set_type_idx, list_set_fn_type),
    );

    // Function 11: `__aipo_list_len(list_ptr: i32) -> i64`
    let list_len_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let list_len_type_idx = emitter.add_type(list_len_fn_type.clone());
    let list_len_fn = build_list_len_function();
    let list_len_func_idx = emitter.add_function(list_len_type_idx, list_len_fn);
    emitter.export_function("__aipo_list_len", list_len_func_idx);
    functions.insert(
        "__aipo_list_len".to_string(),
        (list_len_func_idx, list_len_type_idx, list_len_fn_type),
    );

    // Function 11.5: `__aipo_list_add(list_ptr: i32, value: i64) -> i64`
    let list_add_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I64], vec![WasmType::I64]);
    let list_add_type_idx = emitter.add_type(list_add_fn_type.clone());
    let list_add_fn = build_list_add_function(alloc_func_idx);
    let list_add_func_idx = emitter.add_function(list_add_type_idx, list_add_fn);
    emitter.export_function("__aipo_list_add", list_add_func_idx);
    functions.insert(
        "__aipo_list_add".to_string(),
        (list_add_func_idx, list_add_type_idx, list_add_fn_type),
    );

    // Comparison helpers: string order is byte-wise, and the collection helpers
    // compare elements through the kind the compiler proved, never raw handles.
    let str_cmp_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_cmp_type_idx = emitter.add_type(str_cmp_fn_type.clone());
    let str_cmp_fn = build_string_cmp_function();
    let str_cmp_func_idx = emitter.add_function(str_cmp_type_idx, str_cmp_fn);
    emitter.export_function("__aipo_str_cmp", str_cmp_func_idx);
    functions.insert(
        "__aipo_str_cmp".to_string(),
        (str_cmp_func_idx, str_cmp_type_idx, str_cmp_fn_type),
    );

    let value_eq_fn_type = WasmFnType::new(
        vec![WasmType::I64, WasmType::I64, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let value_eq_type_idx = emitter.add_type(value_eq_fn_type.clone());
    let value_eq_fn = build_value_eq_function(str_cmp_func_idx);
    let value_eq_func_idx = emitter.add_function(value_eq_type_idx, value_eq_fn);
    emitter.export_function("__aipo_value_eq", value_eq_func_idx);
    functions.insert(
        "__aipo_value_eq".to_string(),
        (value_eq_func_idx, value_eq_type_idx, value_eq_fn_type),
    );

    let value_cmp_fn_type = WasmFnType::new(
        vec![WasmType::I64, WasmType::I64, WasmType::I32],
        vec![WasmType::I32],
    );
    let value_cmp_type_idx = emitter.add_type(value_cmp_fn_type.clone());
    let value_cmp_fn = build_value_cmp_function(str_cmp_func_idx);
    let value_cmp_func_idx = emitter.add_function(value_cmp_type_idx, value_cmp_fn);
    emitter.export_function("__aipo_value_cmp", value_cmp_func_idx);
    functions.insert(
        "__aipo_value_cmp".to_string(),
        (value_cmp_func_idx, value_cmp_type_idx, value_cmp_fn_type),
    );

    // Function 11.6: `__aipo_list_contains(list_ptr: i32, value: i64, elem_kind: i32, value_kind: i32) -> i32`
    let list_contains_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I64, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let list_contains_type_idx = emitter.add_type(list_contains_fn_type.clone());
    let list_contains_fn = build_list_contains_function(value_eq_func_idx);
    let list_contains_func_idx = emitter.add_function(list_contains_type_idx, list_contains_fn);
    emitter.export_function("__aipo_list_contains", list_contains_func_idx);
    functions.insert(
        "__aipo_list_contains".to_string(),
        (
            list_contains_func_idx,
            list_contains_type_idx,
            list_contains_fn_type,
        ),
    );

    // Function 11.7: `__aipo_list_insert(list_ptr: i32, index: i32, value: i64) -> i64`
    let list_insert_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I64],
        vec![WasmType::I64],
    );
    let list_insert_type_idx = emitter.add_type(list_insert_fn_type.clone());
    let list_insert_fn = build_list_insert_function(
        list_add_func_idx,
        list_len_func_idx,
        list_get_func_idx,
        list_set_func_idx,
    );
    let list_insert_func_idx = emitter.add_function(list_insert_type_idx, list_insert_fn);
    emitter.export_function("__aipo_list_insert", list_insert_func_idx);
    functions.insert(
        "__aipo_list_insert".to_string(),
        (
            list_insert_func_idx,
            list_insert_type_idx,
            list_insert_fn_type,
        ),
    );

    // Function 11.8: `__aipo_list_remove_last(list_ptr: i32) -> i64`
    let list_remove_last_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let list_remove_last_type_idx = emitter.add_type(list_remove_last_fn_type.clone());
    let list_remove_last_fn = build_list_remove_last_function();
    let list_remove_last_func_idx =
        emitter.add_function(list_remove_last_type_idx, list_remove_last_fn);
    emitter.export_function("__aipo_list_remove_last", list_remove_last_func_idx);
    functions.insert(
        "__aipo_list_remove_last".to_string(),
        (
            list_remove_last_func_idx,
            list_remove_last_type_idx,
            list_remove_last_fn_type,
        ),
    );

    // Function 11.9: `__aipo_list_remove_at(list_ptr: i32, index: i32) -> i64`
    let list_remove_at_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let list_remove_at_type_idx = emitter.add_type(list_remove_at_fn_type.clone());
    let list_remove_at_fn = build_list_remove_at_function();
    let list_remove_at_func_idx = emitter.add_function(list_remove_at_type_idx, list_remove_at_fn);
    emitter.export_function("__aipo_list_remove_at", list_remove_at_func_idx);
    functions.insert(
        "__aipo_list_remove_at".to_string(),
        (
            list_remove_at_func_idx,
            list_remove_at_type_idx,
            list_remove_at_fn_type,
        ),
    );

    // Function 11.10: `__aipo_list_remove(list_ptr: i32, value: i64, elem_kind: i32, value_kind: i32) -> i64`
    let list_remove_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I64, WasmType::I32, WasmType::I32],
        vec![WasmType::I64],
    );
    let list_remove_type_idx = emitter.add_type(list_remove_fn_type.clone());
    let list_remove_fn = build_list_remove_function(list_remove_at_func_idx, value_eq_func_idx);
    let list_remove_func_idx = emitter.add_function(list_remove_type_idx, list_remove_fn);
    emitter.export_function("__aipo_list_remove", list_remove_func_idx);
    functions.insert(
        "__aipo_list_remove".to_string(),
        (
            list_remove_func_idx,
            list_remove_type_idx,
            list_remove_fn_type,
        ),
    );

    // Function 11.11: `__aipo_list_clear(list_ptr: i32) -> i64`
    let list_clear_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let list_clear_type_idx = emitter.add_type(list_clear_fn_type.clone());
    let list_clear_fn = build_list_clear_function();
    let list_clear_func_idx = emitter.add_function(list_clear_type_idx, list_clear_fn);
    emitter.export_function("__aipo_list_clear", list_clear_func_idx);
    functions.insert(
        "__aipo_list_clear".to_string(),
        (list_clear_func_idx, list_clear_type_idx, list_clear_fn_type),
    );

    // Function 11.12: `__aipo_list_count(list_ptr: i32, value: i64, elem_kind: i32, value_kind: i32) -> i64`
    let list_count_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I64, WasmType::I32, WasmType::I32],
        vec![WasmType::I64],
    );
    let list_count_type_idx = emitter.add_type(list_count_fn_type.clone());
    let list_count_fn = build_list_count_function(value_eq_func_idx);
    let list_count_func_idx = emitter.add_function(list_count_type_idx, list_count_fn);
    emitter.export_function("__aipo_list_count", list_count_func_idx);
    functions.insert(
        "__aipo_list_count".to_string(),
        (list_count_func_idx, list_count_type_idx, list_count_fn_type),
    );

    // Function 11.13: `__aipo_list_find(list_ptr: i32, value: i64, elem_kind: i32, value_kind: i32) -> i64`
    let list_find_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I64, WasmType::I32, WasmType::I32],
        vec![WasmType::I64],
    );
    let list_find_type_idx = emitter.add_type(list_find_fn_type.clone());
    let list_find_fn = build_list_find_function(value_eq_func_idx);
    let list_find_func_idx = emitter.add_function(list_find_type_idx, list_find_fn);
    emitter.export_function("__aipo_list_find", list_find_func_idx);
    functions.insert(
        "__aipo_list_find".to_string(),
        (list_find_func_idx, list_find_type_idx, list_find_fn_type),
    );

    // Function 11.14: `__aipo_list_reverse(list_ptr: i32) -> i32`
    let list_reverse_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let list_reverse_type_idx = emitter.add_type(list_reverse_fn_type.clone());
    let list_reverse_fn = build_list_reverse_function();
    let list_reverse_func_idx = emitter.add_function(list_reverse_type_idx, list_reverse_fn);
    emitter.export_function("__aipo_list_reverse", list_reverse_func_idx);
    functions.insert(
        "__aipo_list_reverse".to_string(),
        (
            list_reverse_func_idx,
            list_reverse_type_idx,
            list_reverse_fn_type,
        ),
    );

    // Function 11.14: `__aipo_list_slice(list_ptr: i32, start: i32, end: i32) -> i32`
    let list_slice_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let list_slice_type_idx = emitter.add_type(list_slice_fn_type.clone());
    let list_slice_fn =
        build_list_slice_function(list_new_func_idx, list_add_func_idx, list_get_func_idx);
    let list_slice_func_idx = emitter.add_function(list_slice_type_idx, list_slice_fn);
    emitter.export_function("__aipo_list_slice", list_slice_func_idx);
    functions.insert(
        "__aipo_list_slice".to_string(),
        (list_slice_func_idx, list_slice_type_idx, list_slice_fn_type),
    );

    // Function 11.14b: `__aipo_list_concat(a: i32, b: i32) -> i32`
    let list_concat_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let list_concat_type_idx = emitter.add_type(list_concat_fn_type.clone());
    let list_concat_fn = build_list_concat_function(
        list_new_func_idx,
        list_add_func_idx,
        list_get_func_idx,
        list_len_func_idx,
    );
    let list_concat_func_idx = emitter.add_function(list_concat_type_idx, list_concat_fn);
    emitter.export_function("__aipo_list_concat", list_concat_func_idx);
    functions.insert(
        "__aipo_list_concat".to_string(),
        (
            list_concat_func_idx,
            list_concat_type_idx,
            list_concat_fn_type,
        ),
    );

    // Function 11.15: `__aipo_str_char(ptr: i32, index: i32) -> i32`
    let str_char_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_char_type_idx = emitter.add_type(str_char_fn_type.clone());
    let str_char_fn = build_str_char_function(alloc_func_idx);
    let str_char_func_idx = emitter.add_function(str_char_type_idx, str_char_fn);
    emitter.export_function("__aipo_str_char", str_char_func_idx);
    functions.insert(
        "__aipo_str_char".to_string(),
        (str_char_func_idx, str_char_type_idx, str_char_fn_type),
    );

    // Function 11.16: `__aipo_str_slice(ptr: i32, start: i32, end: i32) -> i32`
    let str_slice_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let str_slice_type_idx = emitter.add_type(str_slice_fn_type.clone());
    let str_slice_fn = build_str_slice_function(alloc_func_idx);
    let str_slice_func_idx = emitter.add_function(str_slice_type_idx, str_slice_fn);
    emitter.export_function("__aipo_str_slice", str_slice_func_idx);
    functions.insert(
        "__aipo_str_slice".to_string(),
        (str_slice_func_idx, str_slice_type_idx, str_slice_fn_type),
    );

    // Function 11.17: `__aipo_str_len(ptr: i32) -> i64`
    let str_len_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let str_len_type_idx = emitter.add_type(str_len_fn_type.clone());
    let str_len_fn = build_str_len_function();
    let str_len_func_idx = emitter.add_function(str_len_type_idx, str_len_fn);
    emitter.export_function("__aipo_str_len", str_len_func_idx);
    functions.insert(
        "__aipo_str_len".to_string(),
        (str_len_func_idx, str_len_type_idx, str_len_fn_type),
    );

    // Function 11.15: `__aipo_list_transform(list_ptr: i32, callback: i32) -> i32`
    let list_transform_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let list_transform_type_idx = emitter.add_type(list_transform_fn_type.clone());
    let list_transform_fn = build_list_transform_function(
        list_new_func_idx,
        list_len_func_idx,
        list_get_func_idx,
        list_set_func_idx,
        indirect_sigs[&1],
        env_global,
    );
    let list_transform_func_idx = emitter.add_function(list_transform_type_idx, list_transform_fn);
    emitter.export_function("__aipo_list_transform", list_transform_func_idx);
    functions.insert(
        "__aipo_list_transform".to_string(),
        (
            list_transform_func_idx,
            list_transform_type_idx,
            list_transform_fn_type,
        ),
    );

    // Function 11.16: `__aipo_list_filter(list_ptr: i32, callback: i32) -> i32`
    let list_filter_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let list_filter_type_idx = emitter.add_type(list_filter_fn_type.clone());
    let list_filter_fn = build_list_filter_function(
        list_new_func_idx,
        list_len_func_idx,
        list_get_func_idx,
        list_add_func_idx,
        indirect_sigs[&1],
        env_global,
    );
    let list_filter_func_idx = emitter.add_function(list_filter_type_idx, list_filter_fn);
    emitter.export_function("__aipo_list_filter", list_filter_func_idx);
    functions.insert(
        "__aipo_list_filter".to_string(),
        (
            list_filter_func_idx,
            list_filter_type_idx,
            list_filter_fn_type,
        ),
    );

    // Function 11.17: `__aipo_list_sort(list_ptr: i32, kind: i32) -> i32`
    let list_sort_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let list_sort_type_idx = emitter.add_type(list_sort_fn_type.clone());
    let list_sort_fn = build_list_sort_function(value_cmp_func_idx);
    let list_sort_func_idx = emitter.add_function(list_sort_type_idx, list_sort_fn);
    emitter.export_function("__aipo_list_sort", list_sort_func_idx);
    functions.insert(
        "__aipo_list_sort".to_string(),
        (list_sort_func_idx, list_sort_type_idx, list_sort_fn_type),
    );

    // Function 11.18: `__aipo_list_sort_by(list_ptr: i32, callback: i32) -> i32`
    let list_sort_by_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let list_sort_by_type_idx = emitter.add_type(list_sort_by_fn_type.clone());
    let list_sort_by_fn =
        build_list_sort_by_function(indirect_sigs[&1], env_global, value_cmp_func_idx);
    let list_sort_by_func_idx = emitter.add_function(list_sort_by_type_idx, list_sort_by_fn);
    emitter.export_function("__aipo_list_sort_by", list_sort_by_func_idx);
    functions.insert(
        "__aipo_list_sort_by".to_string(),
        (
            list_sort_by_func_idx,
            list_sort_by_type_idx,
            list_sort_by_fn_type,
        ),
    );

    // Function 12: `__aipo_range_get(range_ptr: i32, index: i32) -> i64`
    let range_get_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let range_get_type_idx = emitter.add_type(range_get_fn_type.clone());
    let range_get_fn = build_range_get_function();
    let range_get_func_idx = emitter.add_function(range_get_type_idx, range_get_fn);
    emitter.export_function("__aipo_range_get", range_get_func_idx);
    functions.insert(
        "__aipo_range_get".to_string(),
        (range_get_func_idx, range_get_type_idx, range_get_fn_type),
    );

    // Function 13: `__aipo_dict_new(capacity: i32) -> i32`
    let dict_new_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let dict_new_type_idx = emitter.add_type(dict_new_fn_type.clone());
    let dict_new_fn = build_dict_new_function(alloc_func_idx);
    let dict_new_func_idx = emitter.add_function(dict_new_type_idx, dict_new_fn);
    emitter.export_function("__aipo_dict_new", dict_new_func_idx);
    functions.insert(
        "__aipo_dict_new".to_string(),
        (dict_new_func_idx, dict_new_type_idx, dict_new_fn_type),
    );

    // Function 14: `__aipo_dict_set(dict: i32, hash: i64, raw_key: i64, value: i64) -> i64`
    //
    // Both keys travel: the hash answers lookup, the raw key is what `keys()` and
    // `each key, value in dict` hand back, because a hash cannot be reversed.
    let dict_set_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I64, WasmType::I64, WasmType::I64],
        vec![WasmType::I64],
    );
    let dict_set_type_idx = emitter.add_type(dict_set_fn_type.clone());
    let dict_set_fn = build_dict_set_function();
    let dict_set_func_idx = emitter.add_function(dict_set_type_idx, dict_set_fn);
    emitter.export_function("__aipo_dict_set", dict_set_func_idx);
    functions.insert(
        "__aipo_dict_set".to_string(),
        (dict_set_func_idx, dict_set_type_idx, dict_set_fn_type),
    );

    // Function 15: `__aipo_dict_get(dict: i32, key: i64) -> i64`
    let dict_get_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I64], vec![WasmType::I64]);
    let dict_get_type_idx = emitter.add_type(dict_get_fn_type.clone());
    let dict_get_fn = build_dict_get_function();
    let dict_get_func_idx = emitter.add_function(dict_get_type_idx, dict_get_fn);
    emitter.export_function("__aipo_dict_get", dict_get_func_idx);
    functions.insert(
        "__aipo_dict_get".to_string(),
        (dict_get_func_idx, dict_get_type_idx, dict_get_fn_type),
    );

    // Function 15b: `__aipo_dict_lookup(dict: i32, key: i64) -> i64`
    let dict_lookup_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I64], vec![WasmType::I64]);
    let dict_lookup_type_idx = emitter.add_type(dict_lookup_fn_type.clone());
    let dict_lookup_fn = build_dict_lookup_function();
    let dict_lookup_func_idx = emitter.add_function(dict_lookup_type_idx, dict_lookup_fn);
    emitter.export_function("__aipo_dict_lookup", dict_lookup_func_idx);
    functions.insert(
        "__aipo_dict_lookup".to_string(),
        (
            dict_lookup_func_idx,
            dict_lookup_type_idx,
            dict_lookup_fn_type,
        ),
    );

    // Function 16: `__aipo_dict_len(dict: i32) -> i64`
    let dict_len_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let dict_len_type_idx = emitter.add_type(dict_len_fn_type.clone());
    let dict_len_fn = build_dict_len_function();
    let dict_len_func_idx = emitter.add_function(dict_len_type_idx, dict_len_fn);
    emitter.export_function("__aipo_dict_len", dict_len_func_idx);
    functions.insert(
        "__aipo_dict_len".to_string(),
        (dict_len_func_idx, dict_len_type_idx, dict_len_fn_type),
    );

    // Function 17: `__aipo_dict_has(dict: i32, key: i64) -> i32`
    let dict_has_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I64], vec![WasmType::I32]);
    let dict_has_type_idx = emitter.add_type(dict_has_fn_type.clone());
    let dict_has_fn = build_dict_has_function();
    let dict_has_func_idx = emitter.add_function(dict_has_type_idx, dict_has_fn);
    emitter.export_function("__aipo_dict_has", dict_has_func_idx);
    functions.insert(
        "__aipo_dict_has".to_string(),
        (dict_has_func_idx, dict_has_type_idx, dict_has_fn_type),
    );

    // Function 17.1: `__aipo_dict_is_empty(dict: i32) -> i32`
    let dict_is_empty_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let dict_is_empty_type_idx = emitter.add_type(dict_is_empty_fn_type.clone());
    let dict_is_empty_fn = build_dict_is_empty_function();
    let dict_is_empty_func_idx = emitter.add_function(dict_is_empty_type_idx, dict_is_empty_fn);
    emitter.export_function("__aipo_dict_is_empty", dict_is_empty_func_idx);
    functions.insert(
        "__aipo_dict_is_empty".to_string(),
        (
            dict_is_empty_func_idx,
            dict_is_empty_type_idx,
            dict_is_empty_fn_type,
        ),
    );

    // Function 17.2: `__aipo_dict_key_at(dict: i32, index: i32) -> i64`
    let dict_key_at_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let dict_key_at_type_idx = emitter.add_type(dict_key_at_fn_type.clone());
    let dict_key_at_fn = build_dict_key_at_function();
    let dict_key_at_func_idx = emitter.add_function(dict_key_at_type_idx, dict_key_at_fn);
    emitter.export_function("__aipo_dict_key_at", dict_key_at_func_idx);
    functions.insert(
        "__aipo_dict_key_at".to_string(),
        (
            dict_key_at_func_idx,
            dict_key_at_type_idx,
            dict_key_at_fn_type,
        ),
    );

    // Function 17.3: `__aipo_dict_value_at(dict: i32, index: i32) -> i64`
    let dict_value_at_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let dict_value_at_type_idx = emitter.add_type(dict_value_at_fn_type.clone());
    let dict_value_at_fn = build_dict_value_at_function();
    let dict_value_at_func_idx = emitter.add_function(dict_value_at_type_idx, dict_value_at_fn);
    emitter.export_function("__aipo_dict_value_at", dict_value_at_func_idx);
    functions.insert(
        "__aipo_dict_value_at".to_string(),
        (
            dict_value_at_func_idx,
            dict_value_at_type_idx,
            dict_value_at_fn_type,
        ),
    );

    // Function 17.2: `__aipo_dict_remove(dict: i32, key: i64) -> i64`
    let dict_remove_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I64], vec![WasmType::I64]);
    let dict_remove_type_idx = emitter.add_type(dict_remove_fn_type.clone());
    let dict_remove_fn = build_dict_remove_function();
    let dict_remove_func_idx = emitter.add_function(dict_remove_type_idx, dict_remove_fn);
    emitter.export_function("__aipo_dict_remove", dict_remove_func_idx);
    functions.insert(
        "__aipo_dict_remove".to_string(),
        (
            dict_remove_func_idx,
            dict_remove_type_idx,
            dict_remove_fn_type,
        ),
    );

    // Function 17.3: `__aipo_dict_keys(dict: i32) -> i32`
    let dict_keys_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let dict_keys_type_idx = emitter.add_type(dict_keys_fn_type.clone());
    let dict_keys_fn = build_dict_keys_function(list_new_func_idx, list_set_func_idx);
    let dict_keys_func_idx = emitter.add_function(dict_keys_type_idx, dict_keys_fn);
    emitter.export_function("__aipo_dict_keys", dict_keys_func_idx);
    functions.insert(
        "__aipo_dict_keys".to_string(),
        (dict_keys_func_idx, dict_keys_type_idx, dict_keys_fn_type),
    );

    // Function 17.4: `__aipo_dict_values(dict: i32) -> i32`
    let dict_values_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let dict_values_type_idx = emitter.add_type(dict_values_fn_type.clone());
    let dict_values_fn = build_dict_values_function(list_new_func_idx, list_set_func_idx);
    let dict_values_func_idx = emitter.add_function(dict_values_type_idx, dict_values_fn);
    emitter.export_function("__aipo_dict_values", dict_values_func_idx);
    functions.insert(
        "__aipo_dict_values".to_string(),
        (
            dict_values_func_idx,
            dict_values_type_idx,
            dict_values_fn_type,
        ),
    );

    // Function 18: `__aipo_string_hash(ptr: i32) -> i64`
    let string_hash_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let string_hash_type_idx = emitter.add_type(string_hash_fn_type.clone());
    let string_hash_fn = build_string_hash_function();
    let string_hash_func_idx = emitter.add_function(string_hash_type_idx, string_hash_fn);
    emitter.export_function("__aipo_string_hash", string_hash_func_idx);
    functions.insert(
        "__aipo_string_hash".to_string(),
        (
            string_hash_func_idx,
            string_hash_type_idx,
            string_hash_fn_type,
        ),
    );

    // Function 19: `__aipo_str_concat(ptr_a: i32, ptr_b: i32) -> i32`
    let str_concat_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_concat_type_idx = emitter.add_type(str_concat_fn_type.clone());
    let str_concat_fn = build_string_concat_function(alloc_func_idx, unicode_nfc_idx);
    let str_concat_func_idx = emitter.add_function(str_concat_type_idx, str_concat_fn);
    emitter.export_function("__aipo_str_concat", str_concat_func_idx);
    functions.insert(
        "__aipo_str_concat".to_string(),
        (str_concat_func_idx, str_concat_type_idx, str_concat_fn_type),
    );

    // Globals for the provisional-mutation journal.
    //
    // A guarded type validates at a stable boundary, so a write is provisional
    // until the boundary commits. The journal holds the most recent write; canon
    // rolls every participating instance back, and a function body touches at
    // most one field per instance per operation in the fixtures this backend
    // supports.
    let journal_instance_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_journal_instance", journal_instance_idx);
    let journal_value_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    emitter.export_global("__aipo_journal_value", journal_value_idx);
    let journal_offset_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(-1),
    );
    emitter.export_global("__aipo_journal_offset", journal_offset_idx);
    let journal_type_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    emitter.export_global("__aipo_journal_type", journal_type_idx);

    // A second slot, so an operation over two guarded instances can restore both.
    let journal_instance_2_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    let journal_value_2_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(0),
    );
    let journal_offset_2_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(-1),
    );
    let journal_live_2_idx = emitter.add_global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );

    // Function 19.5: `__aipo_str_to_int(ptr: i32) -> i64`
    let str_to_int_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let str_to_int_type_idx = emitter.add_type(str_to_int_fn_type.clone());
    let str_to_int_fn = build_str_to_int_function(
        failure_globals.status_idx,
        failure_globals.message_idx,
        str_concat_func_idx,
        static_strings
            .get(INT_PARSE_PREFIX)
            .copied()
            .unwrap_or_default(),
        static_strings.get("\"").copied().unwrap_or_default(),
    );
    let str_to_int_func_idx = emitter.add_function(str_to_int_type_idx, str_to_int_fn);
    emitter.export_function("__aipo_str_to_int", str_to_int_func_idx);
    functions.insert(
        "__aipo_str_to_int".to_string(),
        (str_to_int_func_idx, str_to_int_type_idx, str_to_int_fn_type),
    );

    // Function 19.9f: `__aipo_str_join(sep: i32, list: i32) -> i32`
    let str_join_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_join_type_idx = emitter.add_type(str_join_fn_type.clone());
    let str_join_fn = build_str_join_function(
        list_len_func_idx,
        list_get_func_idx,
        str_concat_func_idx,
        static_strings.get("").copied().unwrap_or_default(),
    );
    let str_join_func_idx = emitter.add_function(str_join_type_idx, str_join_fn);
    emitter.export_function("__aipo_str_join", str_join_func_idx);
    functions.insert(
        "__aipo_str_join".to_string(),
        (str_join_func_idx, str_join_type_idx, str_join_fn_type),
    );

    // Function 19.9d: `__aipo_str_copy(src: i32, src_off: i32, len: i32) -> i32`
    let str_copy_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let str_copy_type_idx = emitter.add_type(str_copy_fn_type.clone());
    let str_copy_fn = build_str_copy_function(alloc_func_idx);
    let str_copy_func_idx = emitter.add_function(str_copy_type_idx, str_copy_fn);
    emitter.export_function("__aipo_str_copy", str_copy_func_idx);
    functions.insert(
        "__aipo_str_copy".to_string(),
        (str_copy_func_idx, str_copy_type_idx, str_copy_fn_type),
    );

    // Function 19.9g: `__aipo_str_replace(text: i32, from: i32, to: i32) -> i32`
    let str_replace_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let str_replace_type_idx = emitter.add_type(str_replace_fn_type.clone());
    let str_replace_fn = build_str_replace_function(
        str_copy_func_idx,
        str_concat_func_idx,
        static_strings.get("").copied().unwrap_or_default(),
    );
    let str_replace_func_idx = emitter.add_function(str_replace_type_idx, str_replace_fn);
    emitter.export_function("__aipo_str_replace", str_replace_func_idx);
    functions.insert(
        "__aipo_str_replace".to_string(),
        (
            str_replace_func_idx,
            str_replace_type_idx,
            str_replace_fn_type,
        ),
    );

    // Function 19.9e: `__aipo_str_split(text: i32, sep: i32) -> i32`
    let str_split_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_split_type_idx = emitter.add_type(str_split_fn_type.clone());
    let str_split_fn =
        build_str_split_function(list_new_func_idx, list_add_func_idx, str_copy_func_idx);
    let str_split_func_idx = emitter.add_function(str_split_type_idx, str_split_fn);
    emitter.export_function("__aipo_str_split", str_split_func_idx);
    functions.insert(
        "__aipo_str_split".to_string(),
        (str_split_func_idx, str_split_type_idx, str_split_fn_type),
    );

    // Function 19.9c: `__aipo_str_reverse(ptr: i32) -> i32`
    let str_reverse_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let str_reverse_type_idx = emitter.add_type(str_reverse_fn_type.clone());
    let str_reverse_fn =
        build_str_reverse_function(str_concat_func_idx, alloc_func_idx, unicode_nfc_idx);
    let str_reverse_func_idx = emitter.add_function(str_reverse_type_idx, str_reverse_fn);
    emitter.export_function("__aipo_str_reverse", str_reverse_func_idx);
    functions.insert(
        "__aipo_str_reverse".to_string(),
        (
            str_reverse_func_idx,
            str_reverse_type_idx,
            str_reverse_fn_type,
        ),
    );

    // Functions 19.9a/b: `__aipo_str_starts` and `__aipo_str_ends`.
    let str_affix_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    for (name, at_end) in [("__aipo_str_starts", false), ("__aipo_str_ends", true)] {
        let type_idx = emitter.add_type(str_affix_fn_type.clone());
        let func_idx = emitter.add_function(type_idx, build_str_affix_function(at_end));
        emitter.export_function(name, func_idx);
        functions.insert(
            name.to_string(),
            (func_idx, type_idx, str_affix_fn_type.clone()),
        );
    }

    // Function 19.8: `__aipo_str_find(haystack: i32, needle: i32) -> i64`
    let str_find_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let str_find_type_idx = emitter.add_type(str_find_fn_type.clone());
    let str_find_fn = build_str_find_function();
    let str_find_func_idx = emitter.add_function(str_find_type_idx, str_find_fn);
    emitter.export_function("__aipo_str_find", str_find_func_idx);
    functions.insert(
        "__aipo_str_find".to_string(),
        (str_find_func_idx, str_find_type_idx, str_find_fn_type),
    );

    // Function 20: `__aipo_int_to_str(val: i64) -> i32`
    let int_to_str_fn_type = WasmFnType::new(vec![WasmType::I64], vec![WasmType::I32]);
    let int_to_str_type_idx = emitter.add_type(int_to_str_fn_type.clone());
    let int_to_str_fn = build_int_to_str_function(alloc_func_idx);
    let int_to_str_func_idx = emitter.add_function(int_to_str_type_idx, int_to_str_fn);
    emitter.export_function("__aipo_int_to_str", int_to_str_func_idx);

    // `__aipo_float_to_str(value: f64) -> i32`
    let float_to_str_fn_type = WasmFnType::new(vec![WasmType::F64], vec![WasmType::I32]);
    let float_to_str_type_idx = emitter.add_type(float_to_str_fn_type.clone());
    let float_to_str_fn =
        build_float_to_str_function(alloc_func_idx, int_to_str_func_idx, str_concat_func_idx);
    let float_to_str_func_idx = emitter.add_function(float_to_str_type_idx, float_to_str_fn);
    emitter.export_function("__aipo_float_to_str", float_to_str_func_idx);
    functions.insert(
        "__aipo_float_to_str".to_string(),
        (
            float_to_str_func_idx,
            float_to_str_type_idx,
            float_to_str_fn_type,
        ),
    );
    functions.insert(
        "__aipo_int_to_str".to_string(),
        (int_to_str_func_idx, int_to_str_type_idx, int_to_str_fn_type),
    );

    // Function 19.9h: `__aipo_str_format(template: i32, dict: i32, kind: i32) -> i32`
    let str_format_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let str_format_type_idx = emitter.add_type(str_format_fn_type.clone());
    let str_format_fn = build_str_format_function(
        str_concat_func_idx,
        str_copy_func_idx,
        string_hash_func_idx,
        dict_get_func_idx,
        int_to_str_func_idx,
        static_strings.get("").copied().unwrap_or_default(),
    );
    let str_format_func_idx = emitter.add_function(str_format_type_idx, str_format_fn);
    emitter.export_function("__aipo_str_format", str_format_func_idx);
    functions.insert(
        "__aipo_str_format".to_string(),
        (str_format_func_idx, str_format_type_idx, str_format_fn_type),
    );

    // Function 21: `__aipo_bool_to_str(val: i32) -> i32`
    let true_ptr = static_strings.get("true").copied().unwrap_or(0);
    let false_ptr = static_strings.get("false").copied().unwrap_or(0);
    let bool_to_str_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let bool_to_str_type_idx = emitter.add_type(bool_to_str_fn_type.clone());
    let bool_to_str_fn = build_bool_to_str_function(true_ptr, false_ptr);
    let bool_to_str_func_idx = emitter.add_function(bool_to_str_type_idx, bool_to_str_fn);
    emitter.export_function("__aipo_bool_to_str", bool_to_str_func_idx);
    functions.insert(
        "__aipo_bool_to_str".to_string(),
        (
            bool_to_str_func_idx,
            bool_to_str_type_idx,
            bool_to_str_fn_type,
        ),
    );

    // Function 22: `__aipo_str_eq(ptr_a: i32, ptr_b: i32) -> i32`
    let str_eq_fn_type = WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I32]);
    let str_eq_type_idx = emitter.add_type(str_eq_fn_type.clone());
    let str_eq_fn = build_string_eq_function();
    let str_eq_func_idx = emitter.add_function(str_eq_type_idx, str_eq_fn);
    emitter.export_function("__aipo_str_eq", str_eq_func_idx);
    functions.insert(
        "__aipo_str_eq".to_string(),
        (str_eq_func_idx, str_eq_type_idx, str_eq_fn_type),
    );

    // Function 23: `__aipo_bytes_new(len: i32) -> i32`
    let bytes_new_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let bytes_new_type_idx = emitter.add_type(bytes_new_fn_type.clone());
    let bytes_new_fn = build_bytes_new_function(alloc_func_idx);
    let bytes_new_func_idx = emitter.add_function(bytes_new_type_idx, bytes_new_fn);
    emitter.export_function("__aipo_bytes_new", bytes_new_func_idx);
    functions.insert(
        "__aipo_bytes_new".to_string(),
        (bytes_new_func_idx, bytes_new_type_idx, bytes_new_fn_type),
    );

    // Function 24: `__aipo_bytes_get(buf_ptr: i32, index: i32) -> i64`
    let bytes_get_fn_type =
        WasmFnType::new(vec![WasmType::I32, WasmType::I32], vec![WasmType::I64]);
    let bytes_get_type_idx = emitter.add_type(bytes_get_fn_type.clone());
    let bytes_get_fn = build_bytes_get_function();
    let bytes_get_func_idx = emitter.add_function(bytes_get_type_idx, bytes_get_fn);
    emitter.export_function("__aipo_bytes_get", bytes_get_func_idx);
    functions.insert(
        "__aipo_bytes_get".to_string(),
        (bytes_get_func_idx, bytes_get_type_idx, bytes_get_fn_type),
    );

    // Function 25: `__aipo_bytes_set(buf_ptr: i32, index: i32, val: i64) -> i64`
    let bytes_set_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I64],
        vec![WasmType::I64],
    );
    let bytes_set_type_idx = emitter.add_type(bytes_set_fn_type.clone());
    let bytes_set_fn = build_bytes_set_function();
    let bytes_set_func_idx = emitter.add_function(bytes_set_type_idx, bytes_set_fn);
    emitter.export_function("__aipo_bytes_set", bytes_set_func_idx);
    functions.insert(
        "__aipo_bytes_set".to_string(),
        (bytes_set_func_idx, bytes_set_type_idx, bytes_set_fn_type),
    );

    // Function 26: `__aipo_bytes_len(buf_ptr: i32) -> i64`
    let bytes_len_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I64]);
    let bytes_len_type_idx = emitter.add_type(bytes_len_fn_type.clone());
    let bytes_len_fn = build_bytes_len_function();
    let bytes_len_func_idx = emitter.add_function(bytes_len_type_idx, bytes_len_fn);
    emitter.export_function("__aipo_bytes_len", bytes_len_func_idx);
    functions.insert(
        "__aipo_bytes_len".to_string(),
        (bytes_len_func_idx, bytes_len_type_idx, bytes_len_fn_type),
    );

    // Function 26.2: `__aipo_hex_encode(src: i32) -> i32`
    let hex_encode_fn_type = WasmFnType::new(vec![WasmType::I32], vec![WasmType::I32]);
    let hex_encode_type_idx = emitter.add_type(hex_encode_fn_type.clone());
    let hex_encode_fn = build_hex_encode_function(alloc_func_idx);
    let hex_encode_func_idx = emitter.add_function(hex_encode_type_idx, hex_encode_fn);
    emitter.export_function("__aipo_hex_encode", hex_encode_func_idx);
    functions.insert(
        "__aipo_hex_encode".to_string(),
        (hex_encode_func_idx, hex_encode_type_idx, hex_encode_fn_type),
    );

    // Function 26.1: `__aipo_bytes_slice(buf: i32, start: i32, end: i32) -> i32`
    let bytes_slice_fn_type = WasmFnType::new(
        vec![WasmType::I32, WasmType::I32, WasmType::I32],
        vec![WasmType::I32],
    );
    let bytes_slice_type_idx = emitter.add_type(bytes_slice_fn_type.clone());
    let bytes_slice_fn = build_bytes_slice_function(alloc_func_idx);
    let bytes_slice_func_idx = emitter.add_function(bytes_slice_type_idx, bytes_slice_fn);
    emitter.export_function("__aipo_bytes_slice", bytes_slice_func_idx);
    functions.insert(
        "__aipo_bytes_slice".to_string(),
        (
            bytes_slice_func_idx,
            bytes_slice_type_idx,
            bytes_slice_fn_type,
        ),
    );

    // Encoding helpers. They share the `[len][payload]` layout with `String` and
    // `Bytes`; a decoder still copies, because `Bytes` is mutable and canon
    // gives the decoded value independent bytes.
    let encoding_str = |name: &str| static_strings.get(name).copied().unwrap_or_default();
    let (concat_idx, _, _) = functions["__aipo_str_concat"];
    let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
    let (nfc_idx, _, _) = functions["__aipo_nfc"];
    let (trim_idx, _, _) = functions["__aipo_str_trim"];
    let (bytes_new_idx, _, _) = functions["__aipo_bytes_new"];

    let utf8_check_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_utf8_check",
        &[WasmType::I32],
        &[WasmType::I64],
        crate::encoding::build_utf8_check_function,
    );

    let _bytes_decode_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_bytes_decode",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::encoding::build_bytes_decode_function(
                utf8_check_idx,
                bytes_slice_func_idx,
                concat_idx,
                int_to_str_idx,
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::encoding::INVALID_UTF8_PREFIX),
                encoding_str(crate::encoding::UTF8_SEQUENCE_PREFIX),
                encoding_str(crate::encoding::UTF8_SEQUENCE_SUFFIX),
                encoding_str(crate::encoding::UTF8_INCOMPLETE_PREFIX),
            )
        },
    );

    let _utf8_decode_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_utf8_decode",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::encoding::build_utf8_decode_function(
                utf8_check_idx,
                bytes_slice_func_idx,
                nfc_idx,
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::encoding::UTF8_NOT_VALID),
            )
        },
    );

    let _base64_encode_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_base64_encode",
        &[WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || crate::encoding::build_base64_encode_function(alloc_func_idx, encoding_tables),
    );

    let _base64_decode_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_base64_decode",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::encoding::build_base64_decode_function(
                trim_idx,
                bytes_new_idx,
                encoding_tables,
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::encoding::BASE64_PADDING),
                encoding_str(crate::encoding::BASE64_CHARACTER),
                encoding_str(crate::encoding::BASE64_BITS),
            )
        },
    );

    let _hex_decode_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_hex_decode",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::encoding::build_hex_decode_function(
                trim_idx,
                bytes_new_idx,
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::encoding::HEX_ODD_LENGTH),
                encoding_str(crate::encoding::HEX_NON_DIGIT),
            )
        },
    );

    // `path` helpers: pure string manipulation over the shared layout.
    let dot_ptr = encoding_str(".");
    let slash_ptr = encoding_str("/");
    let empty_ptr = encoding_str("");
    let (list_len_idx0, _, _) = functions["__aipo_list_len"];
    let (list_get_idx0, _, _) = functions["__aipo_list_get"];

    let path_is_abs_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_is_absolute",
        &[WasmType::I32],
        &[WasmType::I32],
        crate::path::build_path_is_absolute_function,
    );
    let path_normalize_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_normalize",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::path::build_path_normalize_function(alloc_func_idx, dot_ptr),
    );
    let _path_basename_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_basename",
        &[WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || crate::path::build_path_basename_function(bytes_slice_func_idx),
    );
    let _path_dirname_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_dirname",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::path::build_path_dirname_function(
                bytes_slice_func_idx,
                path_is_abs_idx,
                slash_ptr,
                dot_ptr,
            )
        },
    );
    let _path_ext_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_ext",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::path::build_path_ext_function(bytes_slice_func_idx),
    );
    let _path_join_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_path_join",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::path::build_path_join_function(
                list_len_idx0,
                list_get_idx0,
                concat_idx,
                path_is_abs_idx,
                path_normalize_idx,
                slash_ptr,
                dot_ptr,
                empty_ptr,
            )
        },
    );

    // `binary` helpers: explicit-endian reads/writes plus varints and slice.
    let (list_new_idx_b, _, _) = functions["__aipo_list_new"];
    let (list_set_idx_b, _, _) = functions["__aipo_list_set"];
    let u64_to_str_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_u64_to_str",
        &[WasmType::I64],
        &[WasmType::I32],
        || crate::binary::build_u64_to_str_function(alloc_func_idx),
    );
    {
        use crate::binary::ReadKind;
        let reads: [(&str, u32, bool, ReadKind); 18] = [
            ("i8", 1, false, ReadKind::Signed),
            ("u8", 1, false, ReadKind::Unsigned),
            ("i16_le", 2, false, ReadKind::Signed),
            ("i16_be", 2, true, ReadKind::Signed),
            ("u16_le", 2, false, ReadKind::Unsigned),
            ("u16_be", 2, true, ReadKind::Unsigned),
            ("i32_le", 4, false, ReadKind::Signed),
            ("i32_be", 4, true, ReadKind::Signed),
            ("u32_le", 4, false, ReadKind::Unsigned),
            ("u32_be", 4, true, ReadKind::Unsigned),
            ("i64_le", 8, false, ReadKind::Signed),
            ("i64_be", 8, true, ReadKind::Signed),
            ("u64_le", 8, false, ReadKind::Unsigned),
            ("u64_be", 8, true, ReadKind::Unsigned),
            ("f32_le", 4, false, ReadKind::Float32),
            ("f32_be", 4, true, ReadKind::Float32),
            ("f64_le", 8, false, ReadKind::Float64),
            ("f64_be", 8, true, ReadKind::Float64),
        ];
        for (suffix, size, be, kind) in reads {
            let is_float = matches!(kind, ReadKind::Float32 | ReadKind::Float64);
            let (safe_prefix, safe_suffix) = match (size, kind) {
                (8, ReadKind::Signed) => (
                    encoding_str(crate::binary::INTEGER_PREFIX),
                    encoding_str(crate::binary::SAFE_SUFFIX),
                ),
                (8, ReadKind::Unsigned) => (
                    encoding_str(crate::binary::UNSIGNED_PREFIX),
                    encoding_str(crate::binary::SAFE_SUFFIX),
                ),
                _ => (0, 0),
            };
            add_runtime_helper(
                &mut emitter,
                &mut functions,
                &format!("__aipo_binary_read_{suffix}"),
                &[WasmType::I32, WasmType::I64],
                &[if is_float {
                    WasmType::F64
                } else {
                    WasmType::I64
                }],
                || {
                    crate::binary::build_binary_read_function(
                        size,
                        be,
                        kind,
                        failure_globals.status_idx,
                        failure_globals.message_idx,
                        concat_idx,
                        int_to_str_idx,
                        u64_to_str_idx,
                        safe_prefix,
                        safe_suffix,
                    )
                },
            );
        }
        let writes: [(&str, u32, bool, i64, i64, &str); 14] = [
            (
                "i8",
                1,
                false,
                -128,
                127,
                " out of range for i8 (-128..=127)",
            ),
            ("u8", 1, false, 0, 255, " out of range for u8 (0..=255)"),
            ("i16_le", 2, false, -32_768, 32_767, " out of range for i16"),
            ("i16_be", 2, true, -32_768, 32_767, " out of range for i16"),
            (
                "u16_le",
                2,
                false,
                0,
                65_535,
                " out of range for u16 (0..=65535)",
            ),
            (
                "u16_be",
                2,
                true,
                0,
                65_535,
                " out of range for u16 (0..=65535)",
            ),
            (
                "i32_le",
                4,
                false,
                i64::from(i32::MIN),
                i64::from(i32::MAX),
                " out of range for i32",
            ),
            (
                "i32_be",
                4,
                true,
                i64::from(i32::MIN),
                i64::from(i32::MAX),
                " out of range for i32",
            ),
            (
                "u32_le",
                4,
                false,
                0,
                4_294_967_295,
                " out of range for u32",
            ),
            ("u32_be", 4, true, 0, 4_294_967_295, " out of range for u32"),
            ("i64_le", 8, false, i64::MIN, i64::MAX, ""),
            ("i64_be", 8, true, i64::MIN, i64::MAX, ""),
            (
                "u64_le",
                8,
                false,
                0,
                i64::MAX,
                " must be non-negative for u64",
            ),
            (
                "u64_be",
                8,
                true,
                0,
                i64::MAX,
                " must be non-negative for u64",
            ),
        ];
        for (suffix, size, be, lo, hi, range_suffix) in writes {
            let suffix_ptr = encoding_str(range_suffix);
            add_runtime_helper(
                &mut emitter,
                &mut functions,
                &format!("__aipo_binary_write_{suffix}"),
                &[WasmType::I32, WasmType::I64, WasmType::I64],
                &[WasmType::I64],
                || {
                    crate::binary::build_binary_write_int_function(
                        size,
                        be,
                        lo,
                        hi,
                        failure_globals.status_idx,
                        failure_globals.message_idx,
                        concat_idx,
                        int_to_str_idx,
                        encoding_str(crate::binary::VALUE_PREFIX),
                        suffix_ptr,
                    )
                },
            );
        }
        for (suffix, size, be) in [
            ("f32_le", 4u32, false),
            ("f32_be", 4u32, true),
            ("f64_le", 8u32, false),
            ("f64_be", 8u32, true),
        ] {
            add_runtime_helper(
                &mut emitter,
                &mut functions,
                &format!("__aipo_binary_write_{suffix}"),
                &[WasmType::I32, WasmType::I64, WasmType::F64],
                &[WasmType::I64],
                || crate::binary::build_binary_write_float_function(size, be),
            );
        }
    }
    let _binary_write_varint_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_binary_write_varint",
        &[WasmType::I32, WasmType::I64, WasmType::I64],
        &[WasmType::I64],
        || {
            crate::binary::build_binary_write_varint_function(
                failure_globals.status_idx,
                failure_globals.message_idx,
                concat_idx,
                int_to_str_idx,
                encoding_str(crate::binary::VARINT_PREFIX),
                encoding_str(crate::binary::VARINT_NEGATIVE_SUFFIX),
            )
        },
    );
    let _binary_read_varint_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_binary_read_varint",
        &[WasmType::I32, WasmType::I64],
        &[WasmType::I32],
        || {
            crate::binary::build_binary_read_varint_function(
                failure_globals.status_idx,
                failure_globals.message_idx,
                concat_idx,
                u64_to_str_idx,
                list_new_idx_b,
                list_set_idx_b,
                encoding_str(crate::binary::VARINT_OVERFLOW),
                encoding_str(crate::binary::VARINT_PREFIX),
                encoding_str(crate::binary::VARINT_EXCEEDS_SUFFIX),
                encoding_str(crate::binary::VARINT_UNEXPECTED_END),
            )
        },
    );
    let _binary_slice_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_binary_slice",
        &[WasmType::I32, WasmType::I64, WasmType::I64],
        &[WasmType::I32],
        || crate::binary::build_binary_slice_function(bytes_slice_func_idx),
    );

    // Shallow-copy helpers for the prelude `copy` native.
    let (list_new_idx_c, _, _) = functions["__aipo_list_new"];
    let (list_set_idx_c, _, _) = functions["__aipo_list_set"];
    let (list_len_idx_c, _, _) = functions["__aipo_list_len"];
    let (list_get_idx_c, _, _) = functions["__aipo_list_get"];
    let (dict_new_idx_c, _, _) = functions["__aipo_dict_new"];
    let _list_clone_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_list_clone",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            build_list_clone_function(
                list_new_idx_c,
                list_set_idx_c,
                list_len_idx_c,
                list_get_idx_c,
            )
        },
    );
    let _dict_clone_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_dict_clone",
        &[WasmType::I32],
        &[WasmType::I32],
        || build_dict_clone_function(dict_new_idx_c),
    );

    // `random` helpers over the Rng dict representation and the default
    // generator globals.
    let (dict_lookup_idx_r, _, _) = functions["__aipo_dict_lookup"];
    let (dict_set_idx_r, _, _) = functions["__aipo_dict_set"];
    let (string_hash_idx_r, _, _) = functions["__aipo_string_hash"];
    let splitmix_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_splitmix64",
        &[WasmType::I64, WasmType::I64],
        &[WasmType::I64],
        crate::random::build_splitmix64_function,
    );
    let rng_next_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_next",
        &[WasmType::I32],
        &[WasmType::I64],
        || {
            crate::random::build_rng_next_function(
                splitmix_idx,
                dict_lookup_idx_r,
                dict_set_idx_r,
                string_hash_idx_r,
                encoding_str("seed"),
                encoding_str("step"),
            )
        },
    );
    let rng_next_default_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_next_default",
        &[WasmType::I32],
        &[WasmType::I64],
        || crate::random::build_rng_next_default_function(splitmix_idx, rng_seed_idx, rng_step_idx),
    );
    let _rng_create_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_create",
        &[WasmType::I64],
        &[WasmType::I32],
        || {
            crate::random::build_rng_create_function(
                dict_new_idx_c,
                dict_set_idx_r,
                string_hash_idx_r,
                encoding_str("seed"),
                encoding_str("step"),
            )
        },
    );
    let _rng_int_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_int",
        &[WasmType::I64, WasmType::I64, WasmType::I64],
        &[WasmType::I64],
        || {
            crate::random::build_rng_int_function(
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::random::INT_RANGE_MESSAGE),
            )
        },
    );
    let _rng_choice_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_choice",
        &[WasmType::I64, WasmType::I32],
        &[WasmType::I64],
        || {
            crate::random::build_rng_choice_function(
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(crate::random::CHOICE_EMPTY_MESSAGE),
                list_len_idx_c,
                list_get_idx_c,
            )
        },
    );
    let _rng_shuffle_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_shuffle",
        &[WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || {
            crate::random::build_rng_shuffle_function(
                rng_next_idx,
                list_new_idx_c,
                list_set_idx_c,
                list_len_idx_c,
                list_get_idx_c,
            )
        },
    );
    let _rng_shuffle_default_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_rng_shuffle_default",
        &[WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || {
            crate::random::build_rng_shuffle_function(
                rng_next_default_idx,
                list_new_idx_c,
                list_set_idx_c,
                list_len_idx_c,
                list_get_idx_c,
            )
        },
    );

    // `url.parse` helper plus its path normalizer.
    let url_normalize_path_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_url_normalize_path",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::url::build_url_normalize_path_function(alloc_func_idx),
    );
    let (str_eq_idx_u, _, _) = functions["__aipo_str_eq"];
    let (str_case_idx_u, _, _) = functions["__aipo_str_case"];
    let _url_parse_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_url_parse",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::url::build_url_parse_function(
                bytes_slice_func_idx,
                concat_idx,
                str_case_idx_u,
                str_eq_idx_u,
                string_hash_idx_r,
                dict_new_idx_c,
                dict_set_idx_r,
                url_normalize_path_idx,
                failure_globals.status_idx,
                failure_globals.message_idx,
                encoding_str(""),
                encoding_str(":"),
                encoding_str("//"),
                encoding_str("@"),
                encoding_str("null"),
                encoding_str("http"),
                encoding_str("https"),
                encoding_str("ws"),
                encoding_str("wss"),
                encoding_str("ftp"),
                encoding_str("file"),
                encoding_str("80"),
                encoding_str("443"),
                encoding_str("21"),
                encoding_str(crate::url::ERR_EMPTY),
                encoding_str(crate::url::ERR_NO_SCHEME),
                encoding_str(crate::url::ERR_EMPTY_SCHEME),
                encoding_str(crate::url::ERR_SCHEME_START),
                encoding_str(crate::url::ERR_SCHEME_CHAR),
                encoding_str(crate::url::ERR_SPECIAL_PREFIX),
                encoding_str(crate::url::ERR_SPECIAL_SUFFIX),
                encoding_str(crate::url::ERR_IPV6),
                encoding_str(crate::url::ERR_PORT_PREFIX),
                encoding_str(crate::url::ERR_PORT_SUFFIX),
                encoding_str(crate::url::ERR_NO_HOST),
                [
                    encoding_str("href"),
                    encoding_str("origin"),
                    encoding_str("protocol"),
                    encoding_str("username"),
                    encoding_str("password"),
                    encoding_str("host"),
                    encoding_str("hostname"),
                    encoding_str("port"),
                    encoding_str("pathname"),
                    encoding_str("search"),
                    encoding_str("hash"),
                ],
            )
        },
    );

    // JSON helpers: parser (recursive), display, escape, stringify, accessors.
    let (float_to_str_idx_j, _, _) = functions["__aipo_float_to_str"];
    let (bool_to_str_idx_j, _, _) = functions["__aipo_bool_to_str"];
    let (list_add_idx_j, _, _) = functions["__aipo_list_add"];
    let (dict_has_idx_j, _, _) = functions["__aipo_dict_has"];
    let json_helpers = crate::json::JsonHelpers {
        alloc: alloc_func_idx,
        concat: concat_idx,
        int_to_str: int_to_str_idx,
        float_to_str: float_to_str_idx_j,
        bool_to_str: bool_to_str_idx_j,
        nfc: nfc_idx,
        list_new: list_new_idx_c,
        list_add: list_add_idx_j,
        list_len: list_len_idx_c,
        list_get: list_get_idx_c,
        dict_new: dict_new_idx_c,
        dict_set: dict_set_idx_r,
        dict_has: dict_has_idx_j,
        hash: string_hash_idx_r,
        status: failure_globals.status_idx,
        message: failure_globals.message_idx,
    };
    let json_consts = crate::json::JsonConsts {
        parse_prefix: encoding_str(crate::json::PARSE_PREFIX),
        at_line: encoding_str(crate::json::AT_LINE),
        column: encoding_str(crate::json::COLUMN),
        eof_value: encoding_str(crate::json::EOF_VALUE),
        eof_object: encoding_str(crate::json::EOF_OBJECT),
        eof_list: encoding_str(crate::json::EOF_LIST),
        eof_string: encoding_str(crate::json::EOF_STRING),
        expected_value: encoding_str(crate::json::EXPECTED_VALUE),
        expected_ident: encoding_str(crate::json::EXPECTED_IDENT),
        expected_colon: encoding_str(crate::json::EXPECTED_COLON),
        expected_comma_brace: encoding_str(crate::json::EXPECTED_COMMA_OR_BRACE),
        expected_comma_bracket: encoding_str(crate::json::EXPECTED_COMMA_OR_BRACKET),
        key_string: encoding_str(crate::json::KEY_STRING),
        trailing_comma: encoding_str(crate::json::TRAILING_COMMA),
        trailing_chars: encoding_str(crate::json::TRAILING_CHARS),
        invalid_number: encoding_str(crate::json::INVALID_NUMBER),
        invalid_escape: encoding_str(crate::json::INVALID_ESCAPE),
        control_char: encoding_str(crate::json::CONTROL_CHAR),
        hex_end: encoding_str(crate::json::HEX_END),
        lone_surrogate: encoding_str(crate::json::LONE_SURROGATE),
        dup_prefix: encoding_str(crate::json::DUP_PREFIX),
        dup_suffix: encoding_str(crate::json::DUP_SUFFIX),
        stringify_prefix: encoding_str(crate::json::STRINGIFY_PREFIX),
        nonfinite: encoding_str(crate::json::NONFINITE_MESSAGE),
        parse_nonfinite: encoding_str(crate::json::PARSE_NONFINITE_MESSAGE),
        null_str: encoding_str("null"),
        open_list: encoding_str("["),
        close_list: encoding_str("]"),
        open_dict: encoding_str("#{"),
        close_brace: encoding_str("}"),
        comma_sep: encoding_str(", "),
        colon_sep: encoding_str(": "),
        none_str: encoding_str("none"),
        empty_str: encoding_str(""),
        empty_list: encoding_str("[]"),
        empty_dict: encoding_str("{}"),
        indent2: encoding_str("  "),
        nl: encoding_str("\n"),
        open_brace: encoding_str("{"),
        comma_nl: encoding_str(",\n"),
    };
    let json_parse_string_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_parse_string",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::json::build_json_parse_string_function(&json_helpers, &json_consts),
    );
    let json_parse_number_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_parse_number",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::json::build_json_parse_number_function(&json_helpers, &json_consts),
    );
    let json_parse_value_self = emitter.next_func_idx();
    let json_parse_value_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_parse_value",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::json::build_json_parse_value_function(
                json_parse_value_self,
                json_parse_string_idx,
                json_parse_number_idx,
                &json_helpers,
                &json_consts,
                json_none_ptr,
            )
        },
    );
    let _json_parse_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_parse",
        &[WasmType::I32],
        &[WasmType::I32],
        || {
            crate::json::build_json_parse_function(
                json_parse_value_idx,
                &json_helpers,
                &json_consts,
            )
        },
    );
    let json_display_self = emitter.next_func_idx();
    let _json_display_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_display",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::json::build_json_display_function(json_display_self, &json_helpers, &json_consts),
    );
    let json_escape_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_escape",
        &[WasmType::I32],
        &[WasmType::I32],
        || crate::json::build_json_escape_function(&json_helpers),
    );
    let json_stringify_self = emitter.next_func_idx();
    let _json_stringify_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_stringify",
        &[WasmType::I32, WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || {
            crate::json::build_json_stringify_function(
                json_stringify_self,
                json_escape_idx,
                &json_helpers,
                &json_consts,
            )
        },
    );
    let _json_get_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_get",
        &[WasmType::I32, WasmType::I32],
        &[WasmType::I32],
        || {
            crate::json::build_json_get_function(
                string_hash_idx_r,
                dict_lookup_idx_r,
                dict_has_idx_j,
            )
        },
    );
    let _json_index_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_index",
        &[WasmType::I32, WasmType::I64],
        &[WasmType::I32],
        || crate::json::build_json_index_function(list_len_idx_c, list_get_idx_c),
    );
    let (str_len_idx_j, _, _) = functions["__aipo_str_len"];
    let _json_len_idx = add_runtime_helper(
        &mut emitter,
        &mut functions,
        "__aipo_json_len",
        &[WasmType::I32],
        &[WasmType::I64],
        || crate::json::build_json_len_function(str_len_idx_j, list_len_idx_c),
    );

    let async_helpers = AsyncHelpers {
        task_create_idx: task_create_func_idx,
        await_idx: await_func_idx,
        host_io,
        host_clock,
        fail_globals: failure_globals,
        function_return: None,
        journal: JournalGlobals {
            instance: journal_instance_idx,
            value: journal_value_idx,
            offset: journal_offset_idx,
            live: journal_type_idx,
        },
        journal2: JournalGlobals {
            instance: journal_instance_2_idx,
            value: journal_value_2_idx,
            offset: journal_offset_2_idx,
            live: journal_live_2_idx,
        },
        suppress_boundary: false,
        constructing_type: false,
        env_global,
        rng_seed: rng_seed_idx,
        rng_step: rng_step_idx,
        json_none_ptr,
        json_active_set: json_active_set_idx,
        json_active_depth: json_active_depth_idx,
    };

    // Defaults are applied here, at the call site: the callee's own runtime
    // cannot distinguish "omitted" from "passed the zero value" in Wasm, and
    // padding with zeros silently replaced `count: Int = 1` with `0`.

    // Pass 1: Collect signatures of all declared and anonymous functions.
    //
    // An unannotated parameter has no declared representation, so its Wasm type
    // comes from the arguments the program actually passes to it. Without this a
    // `String` argument crosses the call boundary as a truncated pointer and the
    // callee prints an address instead of the text.
    let param_hints = collect_param_hints(program, &structs);
    let mut next_func_idx = emitter.next_func_idx();
    for func in &func_decls {
        let params = func
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                // A declared pointer type is authoritative: a `none` argument
                // would otherwise widen the parameter to `i64`, and the callee
                // would print a `String` argument as the pointer's number.
                let declared_pointer = param.type_annotation.as_ref().is_some_and(|ty| {
                    matches!(
                        ty.name.as_str(),
                        "String" | "List" | "Dict" | "Bytes" | "Range" | "Task"
                    )
                });
                if declared_pointer {
                    return param_wasm_type(param);
                }
                param_hints
                    .get(&func.name)
                    .and_then(|row| row.get(index).copied())
                    .unwrap_or_else(|| param_wasm_type(param))
            })
            .collect::<Vec<_>>();
        let ret = if func.name.starts_with("__async_body_") {
            Some(WasmType::I64)
        } else {
            resolve_return_type(
                &func.name,
                &func.return_type,
                &func.params,
                &func.body,
                &functions,
                &structs,
            )
        };
        let kind = resolve_return_kind(
            &func.return_type,
            &func.params,
            &func.body,
            &func.name,
            &functions,
            &structs,
        );
        let fn_type = WasmFnType::new(params, ret.into_iter().collect());
        let type_idx = emitter.add_type(fn_type.clone());
        let func_idx = next_func_idx;
        next_func_idx += 1;
        functions.insert(func.name.clone(), (func_idx, type_idx, fn_type));
        functions.return_kinds.insert(func.name.clone(), kind);
    }

    // `__aipo_task_drive` calls a task body through the fixed `(i64, i64) -> i64`
    // signatures and carries every argument widened. A body whose parameter is a
    // pointer (`self`, a struct, `Bool`) or an `f64` would therefore trap on the
    // indirect call: it needs a thunk that narrows the payload back to the declared
    // representation before calling the body.
    let mut async_thunks: Vec<(String, u32, u32, u32, Vec<WasmType>)> = Vec::new();
    for (_, inner_body_name, _) in &async_wrappers {
        let Some((body_idx, _, fn_sig)) = functions.get(inner_body_name).cloned() else {
            continue;
        };
        if fn_sig.params.iter().all(|ty| *ty == WasmType::I64) {
            continue;
        }
        let Some(&type_idx) = indirect_sigs.get(&fn_sig.params.len()) else {
            continue;
        };
        let thunk_idx = next_func_idx;
        next_func_idx += 1;
        async_thunks.push((
            inner_body_name.clone(),
            type_idx,
            thunk_idx,
            body_idx,
            fn_sig.params.clone(),
        ));
    }

    // Module bindings become Wasm globals before any body compiles, so a function
    // that names one resolves it the same way the entry script does.
    //
    // The initializer runs in the entry script, not here: a global starts at zero
    // and `__top_level__` assigns it, which keeps the evaluation order and side
    // effects of `let x = expensive()` intact.
    // A binding may be initialized from an earlier one (`let a = ...; let b =
    // a.values()`), so the earlier bindings are already in the kind environment
    // when the later initializer is classified.
    let module_env: HashMap<String, LocalKind> = HashMap::new();
    // A later `r["k"] = v` at module scope refines `r`'s value kind, the same way
    // the statement prescan does for a local. Without this a `var r = {}` stayed
    // `Dict(Unknown, Unknown)` and `r["items"]` read back as a number.
    // The value written into a dictionary, in program order, is what later decides
    // its element kind. A write whose value names the same dictionary
    // (`r["items"] = r["items"] + [row]`) only says so through its right-hand side,
    // which the resolver below reads directly.
    let mut module_values: HashMap<String, Vec<&HirExpr>> = HashMap::new();
    collect_index_writes(&program.statements, &mut module_values);
    // A later `xs = xs + [row]` at module scope also refines the binding: the list
    // started empty and only the concatenation names its element kind.
    let mut reassignments: HashMap<String, Vec<&HirExpr>> = HashMap::new();
    for statement in &program.statements {
        if let HirStmt::Assign(HirExpr::Identifier(name, _), value, _) = statement {
            reassignments.entry(name.clone()).or_default().push(value);
        }
    }
    // Kinds are learned in two passes. The first records what each `let`/`var` states
    // on its own; the second refines a dictionary from the writes that follow it,
    // which may name a binding declared after the dictionary itself
    // (`var r = {}` … `var row = {...}` … `r["items"] = r["items"] + [row]`).
    let mut module_env: HashMap<String, LocalKind> = module_env;
    for statement in &program.statements {
        let (name, expr) = match statement {
            HirStmt::Let(name, expr, _) | HirStmt::Var(name, expr, _) => (name, expr),
            _ => continue,
        };
        let env_ty = |kind: &LocalKind| match kind {
            LocalKind::Float => WasmType::F64,
            LocalKind::Int => WasmType::I64,
            _ => WasmType::I32,
        };
        let locals_for_expr: HashMap<String, (u32, WasmType, LocalKind)> = module_env
            .iter()
            .map(|(binding, kind)| (binding.clone(), (0, env_ty(kind), kind.clone())))
            .collect();
        let ty = infer_expr_type(
            expr,
            &locals_for_expr,
            &functions,
            &structs,
            &HashMap::new(),
        )
        .unwrap_or(WasmType::I64);
        // Refine any dictionary whose writes name an element kind, before this
        // statement is classified. `let items = r["items"]` must see `r`'s element.
        refine_module_dict_kinds(&program.statements, &mut module_env, &functions, &anon_map);
        let locals_for_expr: HashMap<String, (u32, WasmType, LocalKind)> = module_env
            .iter()
            .map(|(binding, kind)| {
                let ty = match kind {
                    LocalKind::Float => WasmType::F64,
                    LocalKind::Int => WasmType::I64,
                    _ => WasmType::I32,
                };
                (binding.clone(), (0, ty, kind.clone()))
            })
            .collect();
        let mut kind = infer_expr_kind(
            expr,
            &locals_for_expr,
            &functions,
            &HashMap::new(),
            &anon_map,
        );
        // An element read of a dictionary resolves through the writes that name the
        // element kind, which may appear after the dictionary's own declaration.
        if matches!(kind, LocalKind::Unknown)
            && let HirExpr::Index(base, _, _) = expr
            && let HirExpr::Identifier(target, _) = &**base
            && let Some(values) = module_values.get(target)
        {
            let mut env_all = locals_for_expr.clone();
            for (binding, k) in &module_env {
                let ty = match k {
                    LocalKind::Float => WasmType::F64,
                    LocalKind::Int => WasmType::I64,
                    _ => WasmType::I32,
                };
                env_all.entry(binding.clone()).or_insert((0, ty, k.clone()));
            }
            if let Some(observed) = values.iter().find_map(|value| {
                let witness = match value {
                    HirExpr::Binary(BinaryOp::Add, _, right, _) => &**right,
                    other => other,
                };
                match infer_expr_kind(witness, &env_all, &functions, &HashMap::new(), &anon_map) {
                    LocalKind::List(e) if !matches!(*e, LocalKind::Unknown) => {
                        Some(LocalKind::List(e))
                    }
                    LocalKind::Dict(k, v) if !matches!(*v, LocalKind::Unknown) => {
                        Some(LocalKind::Dict(k, v))
                    }
                    LocalKind::String | LocalKind::Int | LocalKind::Float | LocalKind::Bool => {
                        Some(infer_expr_kind(
                            witness,
                            &env_all,
                            &functions,
                            &HashMap::new(),
                            &anon_map,
                        ))
                    }
                    _ => None,
                }
            }) {
                kind = observed;
            }
        }
        module_env.insert(name.clone(), kind.clone());
        let global_idx = emitter.add_global(
            GlobalType {
                val_type: match ty {
                    WasmType::I32 => ValType::I32,
                    WasmType::I64 => ValType::I64,
                    WasmType::F64 => ValType::F64,
                },
                mutable: true,
                shared: false,
            },
            &match ty {
                WasmType::I32 => ConstExpr::i32_const(0),
                WasmType::I64 => ConstExpr::i64_const(0),
                WasmType::F64 => ConstExpr::f64_const(0.0f64.into()),
            },
        );
        functions
            .module_globals
            .insert(name.clone(), (global_idx, ty, kind));
    }

    // Second pass: a dictionary takes the element kind its writes name. This has to
    // see every module binding, so it runs after the first pass has recorded them —
    // `r["items"] = r["items"] + [row]` only makes sense once `row` is known.
    {
        let env_all: HashMap<String, (u32, WasmType, LocalKind)> = module_env
            .iter()
            .map(|(binding, kind)| {
                let ty = match kind {
                    LocalKind::Float => WasmType::F64,
                    LocalKind::Int => WasmType::I64,
                    _ => WasmType::I32,
                };
                (binding.clone(), (0, ty, kind.clone()))
            })
            .collect();
        for (name, values) in &module_values {
            let Some((global_idx, ty, current)) = functions.module_globals.get(name).cloned()
            else {
                continue;
            };
            let LocalKind::Dict(key, existing) = &current else {
                continue;
            };
            if !matches!(**existing, LocalKind::Unknown)
                && !matches!(&**existing, LocalKind::List(e) if matches!(**e, LocalKind::Unknown))
            {
                continue;
            }
            let observed = values
                .iter()
                .filter_map(|value| {
                    let witness = match value {
                        HirExpr::Binary(BinaryOp::Add, _, right, _) => &**right,
                        other => other,
                    };
                    match infer_expr_kind(witness, &env_all, &functions, &HashMap::new(), &anon_map)
                    {
                        LocalKind::List(e) if !matches!(*e, LocalKind::Unknown) => {
                            Some(LocalKind::List(e))
                        }
                        LocalKind::Dict(k, v) if !matches!(*v, LocalKind::Unknown) => {
                            Some(LocalKind::Dict(k, v))
                        }
                        LocalKind::String
                        | LocalKind::Int
                        | LocalKind::Float
                        | LocalKind::Bool
                        | LocalKind::Struct(_)
                        | LocalKind::Bytes
                        | LocalKind::Range
                        | LocalKind::Task
                        | LocalKind::Fn(_) => Some(infer_expr_kind(
                            witness,
                            &env_all,
                            &functions,
                            &HashMap::new(),
                            &anon_map,
                        )),
                        _ => None,
                    }
                })
                .next();
            let Some(observed) = observed else { continue };
            let refined = LocalKind::Dict(key.clone(), Box::new(observed));
            module_env.insert(name.clone(), refined.clone());
            functions
                .module_globals
                .insert(name.clone(), (global_idx, ty, refined));
        }
    }

    // The module bindings are all known now; refine the dictionaries whose writes
    // (at any depth) name an element kind, then publish the refined kinds.
    refine_module_dict_kinds(&program.statements, &mut module_env, &functions, &anon_map);
    for (name, kind) in &module_env {
        if let Some((global_idx, ty, _)) = functions.module_globals.get(name).cloned() {
            functions
                .module_globals
                .insert(name.clone(), (global_idx, ty, kind.clone()));
        }
    }

    // A top-level `let group = task.group()` is a module binding, not a frame local,
    // so the refinement a function-local group gets in `pre_scan_stmts` has to be
    // applied to the published global kind here.
    for statement in &program.statements {
        let HirStmt::Expr(HirExpr::Call(callee, call_args, _)) = statement else {
            continue;
        };
        let HirExpr::Dot(receiver, method, _) = &**callee else {
            continue;
        };
        let HirExpr::Identifier(group_name, _) = &**receiver else {
            continue;
        };
        if method != "spawn" {
            continue;
        }
        let Some(HirExpr::Identifier(spawned, _)) = call_args.first().map(|arg| &arg.value) else {
            continue;
        };
        let Some(kind) = functions
            .return_kinds
            .get(&format!("__async_body_{spawned}"))
            .cloned()
        else {
            continue;
        };
        let Some(LocalKind::List(element)) = module_env.get(group_name) else {
            continue;
        };
        if !matches!(**element, LocalKind::Unknown | LocalKind::Task) {
            continue;
        }
        let refined = LocalKind::List(Box::new(kind));
        module_env.insert(group_name.clone(), refined.clone());
        if let Some((global_idx, ty, _)) = functions.module_globals.get(group_name).cloned() {
            functions
                .module_globals
                .insert(group_name.clone(), (global_idx, ty, refined));
        }
    }

    // A parameter's semantic kind is declared, or else learned from the calls that
    // reach it. Declared kinds seed the table so the learning pass knows how many
    // parameters each function has.
    for func in &func_decls {
        let declared_kinds: Vec<Option<LocalKind>> = func
            .params
            .iter()
            .map(|param| {
                let declared = annotated_kind(param.type_annotation.as_ref(), &structs);
                if !matches!(declared, LocalKind::Unknown) {
                    return Some(declared);
                }
                // A default is a witness for a parameter every call leaves out, so
                // `fn remember(value, into = [])` is known to take a List.
                let default = param.default.as_ref()?;
                let kind = infer_expr_kind(
                    default,
                    &HashMap::new(),
                    &functions,
                    &HashMap::new(),
                    &anon_map,
                );
                (!matches!(kind, LocalKind::Unknown)).then_some(kind)
            })
            .collect();
        functions
            .param_kinds
            .insert(func.name.clone(), declared_kinds);
    }
    let learned_kinds = collect_param_kinds(program, &func_decls, &functions, &structs, &anon_map);
    for (name, learned) in learned_kinds {
        let row = functions.param_kinds.entry(name).or_default();
        for (index, hint) in learned.into_iter().enumerate() {
            if index < row.len() && row[index].is_none() {
                row[index] = hint;
            }
        }
    }

    // Every signature above was resolved before a parameter kind was known, so a
    // result that flows from a function-typed parameter (`fn with_prefix(p, block)
    // { block() + p }`) came out as `i64`. Re-resolve with the learned kinds; two
    // passes let a result that depends on another such result settle.
    for _ in 0..2 {
        for func in &func_decls {
            let ret = if func.name.starts_with("__async_body_") {
                Some(WasmType::I64)
            } else {
                resolve_return_type(
                    &func.name,
                    &func.return_type,
                    &func.params,
                    &func.body,
                    &functions,
                    &structs,
                )
            };
            let kind = resolve_return_kind(
                &func.return_type,
                &func.params,
                &func.body,
                &func.name,
                &functions,
                &structs,
            );
            let Some((func_idx, _, old_sig)) = functions.get(&func.name).cloned() else {
                continue;
            };
            functions.return_kinds.insert(func.name.clone(), kind);
            if old_sig.results.first().copied() == ret {
                continue;
            }
            let new_sig = WasmFnType::new(old_sig.params.clone(), ret.into_iter().collect());
            let type_idx = emitter.add_type(new_sig.clone());
            functions.insert(func.name.clone(), (func_idx, type_idx, new_sig));
        }
    }

    // Every closure body is compiled as its own frame, so which of its free names
    // come from the enclosing frame has to be decided before any body is emitted.
    collect_frame_captures(program, &func_decls, &mut functions, &structs, &anon_map)?;

    // Register async wrapper function signatures (returning task_ptr: i32)
    let mut async_wrapper_infos = Vec::new();
    for (name, inner_body_name, params) in &async_wrappers {
        let params_wasm = params.iter().map(param_wasm_type).collect::<Vec<_>>();
        let fn_type = WasmFnType::new(params_wasm.clone(), vec![WasmType::I32]);
        let type_idx = emitter.add_type(fn_type.clone());
        let func_idx = next_func_idx;
        next_func_idx += 1;
        functions.insert(name.clone(), (func_idx, type_idx, fn_type));
        async_wrapper_infos.push((name.clone(), inner_body_name.clone(), params_wasm, type_idx));
    }

    // An anonymous `async fn` was registered above in the module-binding pass, when
    // its wrapper did not exist yet; without this the call site has no signature and
    // falls back to the body's. Recover the kind now that every wrapper is known.
    for statement in &program.statements {
        let (name, expr) = match statement {
            HirStmt::Let(name, expr, _) | HirStmt::Var(name, expr, _) => (name, expr),
            _ => continue,
        };
        if !matches!(expr, HirExpr::Fn(_)) {
            continue;
        }
        let Some((global_idx, ty, current)) = functions.module_globals.get(name).cloned() else {
            continue;
        };
        if !matches!(current, LocalKind::Unknown) {
            continue;
        }
        let kind = infer_expr_kind(
            expr,
            &HashMap::new(),
            &functions,
            &HashMap::new(),
            &anon_map,
        );
        functions
            .module_globals
            .insert(name.clone(), (global_idx, ty, kind));
    }

    // Pass 1.5: Setup Table 0 for indirect function calls (call_indirect)
    let mut table_indices: HashMap<String, u32> = HashMap::new();
    let anon_wrapper_count = async_wrapper_infos
        .iter()
        .filter(|(name, _, _, _)| name.starts_with("__anon_fn_"))
        .count();
    let table_size = (func_decls.len() + anon_wrapper_count) as u64;
    let table_size = table_size.max(1);
    emitter.enable_table(table_size, Some(table_size));
    // Every table entry is wrapped in a `(i64, ...) -> i64` adapter. The table is
    // shared by closures, list callbacks and task bodies, and a call site cannot
    // know the callee's real representation, so the conversion lives in the entry
    // rather than at each call.
    let mut adapter_specs: Vec<(u32, u32, Vec<WasmType>, Option<WasmType>)> = Vec::new();
    if !func_decls.is_empty() {
        let mut func_indices = Vec::new();
        for (table_idx, func) in func_decls.iter().enumerate() {
            // A driven async body with non-`i64` parameters exposes its thunk, not
            // the body itself, under the name the wrapper and `task.spawn` resolve.
            let func_idx = async_thunks
                .iter()
                .find(|(body, _, _, _, _)| body == &func.name)
                .map_or(functions[&func.name].0, |(_, _, thunk, _, _)| *thunk);
            let (_, _, sig) = &functions[&func.name];
            // A driven async body reaches the table through its thunk, which already
            // takes and returns the uniform types, so the body's own signature says
            // nothing about what the entry actually expects.
            let (entry_params, entry_result) = if func_idx == functions[&func.name].0 {
                (sig.params.clone(), sig.results.first().copied())
            } else {
                (vec![WasmType::I64; sig.params.len()], Some(WasmType::I64))
            };
            let uniform = entry_params.iter().all(|ty| *ty == WasmType::I64)
                && entry_result == Some(WasmType::I64);
            func_indices.push(if uniform {
                func_idx
            } else {
                let adapter_idx = next_func_idx;
                next_func_idx += 1;
                adapter_specs.push((adapter_idx, func_idx, entry_params, entry_result));
                adapter_idx
            });
            table_indices.insert(func.name.clone(), table_idx as u32);
        }
        // A binding holding an anonymous `async fn` calls through its spawn
        // wrapper, so the table entry must be the wrapper, not the body.
        for (name, _, _, _) in &async_wrapper_infos {
            if name.starts_with("__anon_fn_") && !table_indices.contains_key(name) {
                let (func_idx, _, sig) = &functions[name];
                let adapter_idx = next_func_idx;
                next_func_idx += 1;
                adapter_specs.push((
                    adapter_idx,
                    *func_idx,
                    sig.params.clone(),
                    sig.results.first().copied(),
                ));
                table_indices.insert(name.clone(), func_indices.len() as u32);
                func_indices.push(adapter_idx);
            }
        }
        emitter.add_element_segment(0, 0, func_indices);
    }

    // Top-level statements become an entrypoint function `__top_level__`
    let top_level_info = if !program.statements.is_empty() {
        let mut top_locals = HashMap::new();
        let ret = infer_body_return_type(
            &program.statements,
            &mut top_locals,
            &functions,
            &structs,
            &table_indices,
            &anon_map,
        );
        let fn_type = WasmFnType::new(vec![], ret.into_iter().collect());
        let type_idx = emitter.add_type(fn_type.clone());
        let func_idx = next_func_idx;
        functions.insert("__top_level__".to_string(), (func_idx, type_idx, fn_type));
        Some((func_idx, type_idx, ret))
    } else {
        None
    };

    // Pass 2: Compile the body of each function
    for func in &func_decls {
        let (_, type_idx, fn_type) = &functions[&func.name];
        let compiled_fn = compile_function_body(
            &func.name,
            &func.params,
            &fn_type.params,
            fn_type.results.first().copied(),
            *type_idx,
            &func.body,
            &functions,
            &structs,
            &static_strings,
            &table_indices,
            &anon_map,
            &indirect_sigs,
            alloc_func_idx,
            async_helpers,
        )?;
        let assigned_idx = emitter.add_function(*type_idx, compiled_fn);
        emitter.export_function(&func.name, assigned_idx);
    }

    // Emit the narrowing thunks in the order their indices were assigned.
    for (body_name, type_idx, _, body_idx, param_types) in async_thunks {
        let _ = body_name;
        let thunk_fn = build_async_thunk_function(body_idx, &param_types);
        emitter.add_function(type_idx, thunk_fn);
    }

    // Compile async wrapper functions
    for (name, inner_body_name, param_types, type_idx) in async_wrapper_infos {
        let inner_table_idx = table_indices[&inner_body_name];
        let wrapper_fn = build_async_wrapper_function(
            inner_table_idx,
            &param_types,
            async_helpers.task_create_idx,
        );
        let assigned_idx = emitter.add_function(type_idx, wrapper_fn);
        emitter.export_function(&name, assigned_idx);
    }

    // Emit the table adapters in the order their indices were reserved.
    for (_, target, param_types, return_type) in adapter_specs {
        let type_idx = indirect_sigs[&param_types.len()];
        let adapter = build_uniform_adapter_function(target, &param_types, return_type);
        emitter.add_function(type_idx, adapter);
    }

    // Compile top-level entrypoint if present
    if let Some((_, type_idx, ret)) = top_level_info {
        let compiled_fn = compile_function_body(
            "__top_level__",
            &[],
            &[],
            ret,
            type_idx,
            &program.statements,
            &functions,
            &structs,
            &static_strings,
            &table_indices,
            &anon_map,
            &indirect_sigs,
            alloc_func_idx,
            async_helpers,
        )?;
        let assigned_idx = emitter.add_function(type_idx, compiled_fn);
        emitter.export_function("__top_level__", assigned_idx);
    }

    Ok(emitter.finish())
}

/// Learns the semantic kind of each declared parameter from the calls that reach it.
/// Resolves the return type from explicit annotation or infers it from the function body.
fn resolve_return_type(
    func_name: &str,
    annot: &Option<aipo_ast::TypeAnnotation>,
    params: &[HirParam],
    body: &[HirStmt],
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
) -> Option<WasmType> {
    if let Some(ty) = annot {
        match ty.name.as_str() {
            "Float" => Some(WasmType::F64),
            "Bool" => Some(WasmType::I32),
            "None" => None,
            "String" | "Bytes" => Some(WasmType::I32),
            s if structs.contains_key(s) => Some(WasmType::I32),
            _ => Some(WasmType::I64),
        }
    } else {
        let struct_target = if func_name.contains('.') {
            func_name.split('.').next()
        } else {
            None
        };
        let mut locals = HashMap::new();
        for (i, param) in params.iter().enumerate() {
            let ty = param_wasm_type(param);
            let kind = match annotated_kind(param.type_annotation.as_ref(), structs) {
                LocalKind::Unknown
                    if (param.name == "self" || param.is_self)
                        && struct_target.is_some_and(|s| structs.contains_key(s)) =>
                {
                    LocalKind::Struct(struct_target.unwrap().to_string())
                }
                // An unannotated parameter takes the kind the call sites pass, so a
                // function-typed one can answer its own result kind.
                LocalKind::Unknown => functions
                    .param_kinds
                    .get(func_name)
                    .and_then(|row| row.get(i))
                    .cloned()
                    .flatten()
                    .unwrap_or(LocalKind::Unknown),
                other => other,
            };
            locals.insert(param.name.clone(), (i as u32, ty, kind));
        }
        infer_body_return_type(
            body,
            &mut locals,
            functions,
            structs,
            &HashMap::new(),
            &HashMap::new(),
        )
    }
}

/// Resolves the semantic kind of a function's result.
///
/// A declared contract is authoritative. Otherwise the first `return` with a value
/// decides, which is what makes `P:alive() { return self.h > 0 }` render as a bool.
fn resolve_return_kind(
    annot: &Option<aipo_ast::TypeAnnotation>,
    params: &[HirParam],
    body: &[HirStmt],
    func_name: &str,
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
) -> LocalKind {
    if let Some(ty) = annot {
        return annotated_kind(Some(ty), structs);
    }
    let struct_target = if func_name.contains('.') {
        func_name.split('.').next()
    } else {
        None
    };
    let mut locals = HashMap::new();
    for (i, param) in params.iter().enumerate() {
        let ty = param_wasm_type(param);
        let kind = match annotated_kind(param.type_annotation.as_ref(), structs) {
            LocalKind::Unknown
                if (param.name == "self" || param.is_self)
                    && struct_target.is_some_and(|s| structs.contains_key(s)) =>
            {
                LocalKind::Struct(struct_target.unwrap().to_string())
            }
            LocalKind::Unknown => functions
                .param_kinds
                .get(func_name)
                .and_then(|row| row.get(i))
                .cloned()
                .flatten()
                .unwrap_or(LocalKind::Unknown),
            other => other,
        };
        locals.insert(param.name.clone(), (i as u32, ty, kind));
    }
    infer_body_return_kind(
        body,
        &mut locals,
        functions,
        structs,
        &HashMap::new(),
        &HashMap::new(),
    )
    .unwrap_or(LocalKind::Unknown)
}

/// Scans statements for the semantic kind of the value they return.
///
/// Mirrors [`infer_body_return_type`], including the `match`/`attempt` bodies that
/// can carry the only return, but answers with the rendering kind instead of the
/// Wasm representation.
fn infer_body_return_kind(
    body: &[HirStmt],
    locals: &mut HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
) -> Option<LocalKind> {
    for stmt in body {
        match stmt {
            HirStmt::Let(name, expr, _) | HirStmt::Var(name, expr, _) => {
                let ty = infer_expr_type(expr, locals, functions, structs, table_indices)
                    .unwrap_or(WasmType::I64);
                let kind = infer_expr_kind(expr, locals, functions, table_indices, anon_map);
                let idx = locals.len() as u32;
                locals.insert(name.clone(), (idx, ty, kind));
            }
            HirStmt::Return(Some(expr), _) => {
                let kind = infer_expr_kind(expr, locals, functions, table_indices, anon_map);
                if !matches!(kind, LocalKind::Unknown | LocalKind::None) {
                    return Some(kind);
                }
            }
            HirStmt::If(s) => {
                if let Some(kind) = infer_body_return_kind(
                    &s.then_branch,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(kind);
                }
                for (_, elif_body) in &s.elif_branches {
                    if let Some(kind) = infer_body_return_kind(
                        elif_body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    ) {
                        return Some(kind);
                    }
                }
                if let Some(else_branch) = &s.else_branch
                    && let Some(kind) = infer_body_return_kind(
                        else_branch,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    )
                {
                    return Some(kind);
                }
            }
            HirStmt::While(_, loop_body, _)
            | HirStmt::Loop(loop_body, _)
            | HirStmt::Repeat(_, _, loop_body, _)
            | HirStmt::Each(_, _, loop_body, _) => {
                if let Some(kind) = infer_body_return_kind(
                    loop_body,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(kind);
                }
            }
            HirStmt::AwaitDo(stmts, _) => {
                if let Some(kind) = infer_body_return_kind(
                    stmts,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(kind);
                }
            }
            HirStmt::Match(match_stmt) => {
                for arm in &match_stmt.when_arms {
                    if let Some(kind) = infer_body_return_kind(
                        &arm.body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    ) {
                        return Some(kind);
                    }
                }
                if let Some(else_body) = &match_stmt.else_arm
                    && let Some(kind) = infer_body_return_kind(
                        else_body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    )
                {
                    return Some(kind);
                }
            }
            HirStmt::Attempt(attempt) => {
                if let Some(kind) = infer_body_return_kind(
                    &attempt.body,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(kind);
                }
                if let Some(kind) = infer_body_return_kind(
                    &attempt.handler,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(kind);
                }
            }
            _ => {}
        }
    }
    // An expression in final position is the implicit return.
    if let Some(HirStmt::Expr(expr)) = body.last() {
        let kind = infer_expr_kind(expr, locals, functions, table_indices, anon_map);
        if !matches!(kind, LocalKind::Unknown | LocalKind::None) {
            return Some(kind);
        }
    }
    None
}

/// Scans statements to deduce the return type of a block or function body.
fn infer_body_return_type(
    body: &[HirStmt],
    locals: &mut HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
) -> Option<WasmType> {
    let mut has_return = false;
    for stmt in body {
        match stmt {
            HirStmt::Let(name, expr, _) | HirStmt::Var(name, expr, _) => {
                let ty = infer_expr_type(expr, locals, functions, structs, table_indices)
                    .unwrap_or(WasmType::I64);
                let kind = infer_expr_kind(expr, locals, functions, table_indices, anon_map);
                let idx = locals.len() as u32;
                locals.insert(name.clone(), (idx, ty, kind));
            }
            HirStmt::Return(Some(expr), _) => {
                has_return = true;
                if let Ok(ty) = infer_expr_type(expr, locals, functions, structs, table_indices) {
                    return Some(ty);
                }
            }
            HirStmt::Return(None, _) => {
                return None;
            }
            HirStmt::If(s) => {
                if let Some(ty) = infer_body_return_type(
                    &s.then_branch,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(ty);
                }
                for (_, elif_body) in &s.elif_branches {
                    if let Some(ty) = infer_body_return_type(
                        elif_body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    ) {
                        return Some(ty);
                    }
                }
                if let Some(else_branch) = &s.else_branch
                    && let Some(ty) = infer_body_return_type(
                        else_branch,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    )
                {
                    return Some(ty);
                }
            }
            HirStmt::While(_, loop_body, _)
            | HirStmt::Loop(loop_body, _)
            | HirStmt::Repeat(_, _, loop_body, _)
            | HirStmt::Each(_, _, loop_body, _) => {
                if let Some(ty) = infer_body_return_type(
                    loop_body,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(ty);
                }
            }
            HirStmt::AwaitDo(stmts, _) => {
                if let Some(ty) = infer_body_return_type(
                    stmts,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(ty);
                }
            }
            // `match` and `attempt` bodies can return; a function whose only
            // returns live inside them still has a result type. Missing this made
            // such functions compile as void while emitting `return value`.
            HirStmt::Match(match_stmt) => {
                for arm in &match_stmt.when_arms {
                    if let Some(ty) = infer_body_return_type(
                        &arm.body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    ) {
                        return Some(ty);
                    }
                }
                if let Some(else_body) = &match_stmt.else_arm
                    && let Some(ty) = infer_body_return_type(
                        else_body,
                        locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                    )
                {
                    return Some(ty);
                }
            }
            HirStmt::Attempt(attempt) => {
                if let Some(ty) = infer_body_return_type(
                    &attempt.body,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(ty);
                }
                if let Some(ty) = infer_body_return_type(
                    &attempt.handler,
                    locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                ) {
                    return Some(ty);
                }
            }
            _ => {}
        }
    }
    // If the last statement is an expression statement, its type is the implicit return
    if let Some(HirStmt::Expr(expr)) = body.last()
        && let Ok(ty) = infer_expr_type(expr, locals, functions, structs, table_indices)
    {
        return Some(ty);
    }
    if has_return {
        Some(WasmType::I64)
    } else {
        None
    }
}

/// Recursively scans statements to register all declared locals and helpers.
#[allow(clippy::too_many_arguments)]
fn pre_scan_stmts(
    stmts: &[HirStmt],
    params_count: usize,
    locals: &mut HashMap<String, (u32, WasmType, LocalKind)>,
    declared_locals: &mut Vec<WasmType>,
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    repeat_id: &mut u32,
    boxed: &HashSet<String>,
) -> Result<(), WasmCompileError> {
    for stmt in stmts {
        match stmt {
            // `group.spawn(f, [..])` refines the group's element kind to what `f`
            // returns, so the list `group.wait()` builds renders its values instead
            // of the pointers they are stored as.
            HirStmt::Expr(HirExpr::Call(callee, call_args, _))
                if matches!(
                    &**callee,
                    HirExpr::Dot(receiver, method, _)
                        if method == "spawn"
                            && matches!(&**receiver, HirExpr::Identifier(_, _))
                ) =>
            {
                if let HirExpr::Dot(receiver, _, _) = &**callee
                    && let HirExpr::Identifier(group_name, _) = &**receiver
                    && let Some((_, _, LocalKind::List(element))) = locals.get_mut(group_name)
                    && let Some(kind) = call_args.first().and_then(|arg| match &arg.value {
                        HirExpr::Identifier(spawned, _) => functions
                            .return_kinds
                            .get(&format!("__async_body_{spawned}"))
                            .cloned(),
                        _ => None,
                    })
                {
                    // `Task` is the placeholder a freshly opened group carries; the
                    // first spawn replaces it with what the members actually return.
                    if matches!(**element, LocalKind::Unknown | LocalKind::Task) {
                        **element = kind;
                    } else if **element != kind {
                        **element = LocalKind::Unknown;
                    }
                }
            }
            HirStmt::Let(name, init_expr, _) | HirStmt::Var(name, init_expr, _) => {
                let ty = infer_expr_type(init_expr, locals, functions, structs, table_indices)
                    .unwrap_or(WasmType::I64);
                let kind = infer_expr_kind(init_expr, locals, functions, table_indices, anon_map);
                let idx = (params_count + declared_locals.len()) as u32;
                // A closure captures the cell, not a copy: the frame's slot holds the
                // cell address and every read and write below goes through it.
                let (slot_ty, kind) = if boxed.contains(name) {
                    (WasmType::I32, LocalKind::Cell(ty, Box::new(kind)))
                } else {
                    (ty, kind)
                };
                declared_locals.push(slot_ty);
                locals.insert(name.clone(), (idx, slot_ty, kind));
            }
            HirStmt::CompoundAssign(op, HirExpr::Identifier(name, _), _, _)
                if *op == BinaryOp::Add
                    && locals
                        .get(name)
                        .is_some_and(|(_, _, k)| *k == LocalKind::String) =>
            {
                // String compound addition preserves String kind!
            }
            HirStmt::Assign(HirExpr::Identifier(name, _), value, _)
            | HirStmt::CompoundAssign(_, HirExpr::Identifier(name, _), value, _) => {
                let assigned = infer_expr_kind(value, locals, functions, table_indices, anon_map);
                if let Some((_, _, kind)) = locals.get_mut(name)
                    && *kind != assigned
                {
                    // A list that grows by concatenation keeps its element kind: the
                    // right-hand side may know what the empty literal did not.
                    let refined = match (&*kind, &assigned) {
                        (LocalKind::List(existing), LocalKind::List(found))
                            if matches!(**existing, LocalKind::Unknown) =>
                        {
                            Some(LocalKind::List(found.clone()))
                        }
                        _ => None,
                    };
                    *kind = refined.unwrap_or(LocalKind::Unknown);
                }
            }
            // `r["items"] = [row]` refines the dictionary's value kind. Without it a
            // `var r = {}` stays `Dict(Unknown, Unknown)` and a later `r["items"]`
            // answered `i64`, so a List handle read back as a number.
            HirStmt::Assign(HirExpr::Index(base, _, _), value, _) => {
                if let HirExpr::Identifier(name, _) = &**base {
                    let value_kind =
                        infer_expr_kind(value, locals, functions, table_indices, anon_map);
                    // `r` may be a module binding, which the frame does not hold; the
                    // module table is where its refined kind lives.
                    if let Some((_, _, kind)) = locals.get_mut(name)
                        && let LocalKind::Dict(_, existing) = kind
                        && !matches!(value_kind, LocalKind::Unknown)
                    {
                        // A dictionary holds one static kind here, because everything
                        // is stored in a raw `i64` slot. Mixing a number into a
                        // dictionary that already holds strings would make the read
                        // side interpret a pointer as a number (or the reverse), so
                        // the first kind wins and a conflicting write is refused
                        // rather than silently rendered wrongly.
                        // Two values agree when their kinds are equal, when either side
                        // is still unknown, or when both are lists/dicts — a container's
                        // element kind may be discovered later.
                        let compatible = **existing == value_kind
                            || matches!(**existing, LocalKind::Unknown)
                            || matches!(value_kind, LocalKind::Unknown)
                            || matches!(
                                (&**existing, &value_kind),
                                (LocalKind::List(_), LocalKind::List(_))
                                    | (LocalKind::Dict(..), LocalKind::Dict(..))
                            );
                        // A container whose element kind is still unknown is refined by
                        // the write, not merely accepted as "compatible".
                        let is_vague = matches!(**existing, LocalKind::Unknown)
                            || matches!(&**existing, LocalKind::List(e) if matches!(**e, LocalKind::Unknown))
                            || matches!(&**existing, LocalKind::Dict(_, v) if matches!(**v, LocalKind::Unknown));
                        if is_vague {
                            **existing = value_kind.clone();
                        } else if !compatible {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: format!(
                                    "dictionary `{name}` mixes a {} value with a {} one; \
                                     use --engine=vm for a heterogeneous dictionary",
                                    kind_label(existing),
                                    kind_label(&value_kind)
                                ),
                                span: value.span(),
                            });
                        }
                    }
                }
            }
            HirStmt::If(s) => {
                pre_scan_stmts(
                    &s.then_branch,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
                for (_, elif_body) in &s.elif_branches {
                    pre_scan_stmts(
                        elif_body,
                        params_count,
                        locals,
                        declared_locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                        repeat_id,
                        boxed,
                    )?;
                }
                if let Some(else_branch) = &s.else_branch {
                    pre_scan_stmts(
                        else_branch,
                        params_count,
                        locals,
                        declared_locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                        repeat_id,
                        boxed,
                    )?;
                }
            }
            HirStmt::While(_, body, _) | HirStmt::Loop(body, _) => {
                pre_scan_stmts(
                    body,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
            }
            HirStmt::Repeat(_, maybe_index, body, _) => {
                *repeat_id += 1;
                let id = *repeat_id;
                // repeat_limit slot
                let limit_idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I64);
                locals.insert(
                    format!("__repeat_limit_{id}"),
                    (limit_idx, WasmType::I64, LocalKind::Int),
                );
                // repeat_idx slot
                let idx_idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I64);
                locals.insert(
                    format!("__repeat_idx_{id}"),
                    (idx_idx, WasmType::I64, LocalKind::Int),
                );
                // user index variable if specified
                if let Some(name) = maybe_index {
                    let user_idx = (params_count + declared_locals.len()) as u32;
                    declared_locals.push(WasmType::I64);
                    locals.insert(name.clone(), (user_idx, WasmType::I64, LocalKind::Int));
                }
                pre_scan_stmts(
                    body,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
            }
            HirStmt::Match(match_stmt) => {
                *repeat_id += 1;
                let id = *repeat_id;
                let slot = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I64);
                locals.insert(
                    format!("__match_target_{id}"),
                    (slot, WasmType::I64, LocalKind::Unknown),
                );
                // Destructured fields keep the representation the struct layout
                // assigns them, so `when { name, age }` prints the string field
                // instead of its pointer.
                let target_kind = infer_expr_kind(
                    &match_stmt.target,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                );
                for arm in &match_stmt.when_arms {
                    for pat in &arm.patterns {
                        match pat {
                            aipo_hir::HirMatchPattern::Destructure(fields) => {
                                for f in fields {
                                    if !locals.contains_key(f) {
                                        let slot = (params_count + declared_locals.len()) as u32;
                                        declared_locals.push(WasmType::I64);
                                        let kind = struct_field_kind(&target_kind, f, structs);
                                        locals.insert(f.clone(), (slot, WasmType::I64, kind));
                                    }
                                }
                            }
                            aipo_hir::HirMatchPattern::Variant { payload, .. } => {
                                let fields: &[String] = match payload {
                                    aipo_hir::HirVariantPatternPayload::Unit => &[][..],
                                    aipo_hir::HirVariantPatternPayload::Tuple(ids) => {
                                        ids.as_slice()
                                    }
                                    aipo_hir::HirVariantPatternPayload::Struct(ids) => {
                                        ids.as_slice()
                                    }
                                };
                                for f in fields {
                                    if !locals.contains_key(f) {
                                        let slot = (params_count + declared_locals.len()) as u32;
                                        declared_locals.push(WasmType::I64);
                                        let kind = match payload {
                                            aipo_hir::HirVariantPatternPayload::Struct(_) => {
                                                struct_field_kind(&target_kind, f, structs)
                                            }
                                            _ => LocalKind::Unknown,
                                        };
                                        locals.insert(f.clone(), (slot, WasmType::I64, kind));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    let arm_body = &arm.body;
                    pre_scan_stmts(
                        arm_body,
                        params_count,
                        locals,
                        declared_locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                        repeat_id,
                        boxed,
                    )?;
                }
                if let Some(else_body) = &match_stmt.else_arm {
                    pre_scan_stmts(
                        else_body,
                        params_count,
                        locals,
                        declared_locals,
                        functions,
                        structs,
                        table_indices,
                        anon_map,
                        repeat_id,
                        boxed,
                    )?;
                }
            }
            HirStmt::Attempt(attempt_stmt) => {
                // The error binding points at the static string pool, like any
                // other string value.
                if let Some(err_name) = &attempt_stmt.error_binding {
                    let slot = (params_count + declared_locals.len()) as u32;
                    declared_locals.push(WasmType::I32);
                    locals.insert(err_name.clone(), (slot, WasmType::I32, LocalKind::String));
                }
                pre_scan_stmts(
                    &attempt_stmt.body,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
                pre_scan_stmts(
                    &attempt_stmt.handler,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
            }
            HirStmt::Each(bindings, iterable, body, _) => {
                *repeat_id += 1;
                let id = *repeat_id;
                let seq_idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I32);
                locals.insert(
                    format!("__each_seq_{id}"),
                    (
                        seq_idx,
                        WasmType::I32,
                        LocalKind::List(Box::new(LocalKind::Unknown)),
                    ),
                );
                let cur_idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I64);
                locals.insert(
                    format!("__each_cursor_{id}"),
                    (cur_idx, WasmType::I64, LocalKind::Int),
                );
                let len_idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I64);
                locals.insert(
                    format!("__each_len_{id}"),
                    (len_idx, WasmType::I64, LocalKind::Int),
                );
                // A single binding takes the element kind of the collection; with two
                // bindings the first is the key/index (`Int`) and the second is the
                // value (`String` for `keys`, the element otherwise).
                // The frame's copy of a module binding predates the write pass that
                // refined it, so consult the module table when the frame's kind is
                // the less specific of the two.
                let mut iterable_kind =
                    infer_expr_kind(iterable, locals, functions, table_indices, anon_map);
                // `r["items"]` is an element read of module state.
                let module_owner = match iterable {
                    HirExpr::Identifier(name, _) => Some(name.as_str()),
                    HirExpr::Index(base, _, _) => match &**base {
                        HirExpr::Identifier(name, _) => Some(name.as_str()),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(owner) = module_owner
                    && let Some((_, _, refined)) = functions.module_globals.get(owner)
                {
                    let frame_is_vague = matches!(iterable_kind, LocalKind::Unknown)
                        || matches!(&iterable_kind, LocalKind::List(e) if matches!(**e, LocalKind::Unknown))
                        || matches!(&iterable_kind, LocalKind::Dict(_, v) if matches!(**v, LocalKind::Unknown));
                    if frame_is_vague {
                        let refined = match iterable {
                            HirExpr::Index(..) => match refined {
                                LocalKind::Dict(_, value) => (**value).clone(),
                                other => other.clone(),
                            },
                            _ => refined.clone(),
                        };
                        iterable_kind = refined;
                    }
                }
                let element_kind = match &iterable_kind {
                    LocalKind::List(element) => (**element).clone(),
                    LocalKind::Dict(_, value) => (**value).clone(),
                    _ => LocalKind::Unknown,
                };
                // A `Dict` iterates String keys, and its second binding holds the
                // value kind. A `List`/`Range` keeps the positional `Int` index.
                let is_dict = matches!(iterable_kind, LocalKind::Dict(..));
                // A `String` iterates one-character Strings, so its binding is a string
                // pointer, not an element index. Leaving it `Unknown`/`i64` made the
                // printer treat the pointer as an `Int` and emit its address.
                let is_string = matches!(iterable_kind, LocalKind::String);
                for (position, name) in bindings.iter().enumerate() {
                    let wanted = if (bindings.len() > 1 && position == 0 && is_dict)
                        || (bindings.len() == 1 && is_string)
                    {
                        WasmType::I32
                    } else {
                        WasmType::I64
                    };
                    // A name rebound by a second loop keeps the slot the first loop
                    // gave it: a local's Wasm type is fixed at declaration, and a
                    // second `each k in ...` cannot turn an `i64` slot into an `i32`.
                    // A captured binding needs an `i32` slot for its cell pointer, so
                    // a value-typed slot from an earlier loop is replaced instead.
                    let existing = locals.get(name).cloned();
                    // The value's representation, which is what a cell holds, is not
                    // the slot's representation when the slot is a cell pointer.
                    let value_ty = match &existing {
                        Some((_, _, LocalKind::Cell(value_ty, _))) => *value_ty,
                        Some((_, existing_ty, _)) => *existing_ty,
                        None => wanted,
                    };
                    let (slot, slot_ty) = if boxed.contains(name) {
                        match existing {
                            Some((slot, WasmType::I32, LocalKind::Cell(..))) => {
                                (slot, WasmType::I32)
                            }
                            _ => {
                                let fresh = (params_count + declared_locals.len()) as u32;
                                declared_locals.push(WasmType::I32);
                                (fresh, WasmType::I32)
                            }
                        }
                    } else {
                        match existing {
                            Some((slot, ty, _)) => (slot, ty),
                            None => {
                                let fresh = (params_count + declared_locals.len()) as u32;
                                declared_locals.push(wanted);
                                (fresh, wanted)
                            }
                        }
                    };
                    let kind = if bindings.len() > 1 {
                        match (is_dict, position) {
                            (true, 0) => LocalKind::String,
                            (_, 0) => LocalKind::Int,
                            (_, _) => element_kind.clone(),
                        }
                    } else if is_dict || is_string {
                        LocalKind::String
                    } else {
                        element_kind.clone()
                    };
                    // A binding a closure captures lives in a cell; the loop body
                    // allocates a fresh one per iteration, so three closures built by
                    // one loop keep three values.
                    let kind = if boxed.contains(name) {
                        LocalKind::Cell(value_ty, Box::new(kind))
                    } else {
                        kind
                    };
                    locals.insert(name.clone(), (slot, slot_ty, kind));
                }
                pre_scan_stmts(
                    body,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
            }
            HirStmt::AwaitDo(stmts, _) => {
                pre_scan_stmts(
                    stmts,
                    params_count,
                    locals,
                    declared_locals,
                    functions,
                    structs,
                    table_indices,
                    anon_map,
                    repeat_id,
                    boxed,
                )?;
            }
            HirStmt::FnDecl(f) => {
                let idx = (params_count + declared_locals.len()) as u32;
                declared_locals.push(WasmType::I32);
                let fn_kind = if let Some(anon_name) = anon_map.get(&f.span) {
                    if let Some((_, type_idx, _)) = functions.get(anon_name) {
                        LocalKind::Fn(*type_idx)
                    } else {
                        LocalKind::Unknown
                    }
                } else {
                    LocalKind::Unknown
                };
                locals.insert(f.name.clone(), (idx, WasmType::I32, fn_kind));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Decides which frame locals a nested closure captures, before any body compiles.
///
/// A closure body is emitted as its own Wasm frame, so a name it does not declare
/// can only arrive through an environment the creation site builds. Knowing the
/// capture list up front is what lets the owning frame keep those locals in a shared
/// cell and lets the body read and write the same cell.
fn collect_frame_captures(
    program: &HirProgram,
    func_decls: &[HirFunctionDecl],
    functions: &mut FunctionTable,
    structs: &HashMap<String, StructLayout>,
    anon_map: &HashMap<SourceSpan, String>,
) -> Result<(), WasmCompileError> {
    // The entry script is a frame too. Its module bindings are globals, so only the
    // locals it declares here can be captured.
    let mut top_locals = HashMap::new();
    let mut top_declared = Vec::new();
    let mut top_repeat = 0;
    pre_scan_stmts(
        &program.statements,
        0,
        &mut top_locals,
        &mut top_declared,
        functions,
        structs,
        &HashMap::new(),
        anon_map,
        &mut top_repeat,
        &HashSet::new(),
    )?;
    for name in functions.module_globals.keys() {
        top_locals.remove(name);
    }
    analyze_frame(
        "__top_level__",
        &program.statements,
        &top_locals,
        functions,
        structs,
        anon_map,
    )?;

    for decl in func_decls {
        // A closure's frame is analyzed recursively by `analyze_frame`, which
        // knows the cells it captures from its creation site. Re-analyzing it here
        // with only its own body would drop those captures and leave the body
        // reading unbound names.
        if decl.name.contains("__anon_fn_") {
            continue;
        }
        let mut locals = HashMap::new();
        let mut declared = Vec::new();
        seed_frame_params(&decl.name, &decl.params, functions, structs, &mut locals);
        let mut repeat_id = 0;
        pre_scan_stmts(
            &decl.body,
            decl.params.len(),
            &mut locals,
            &mut declared,
            functions,
            structs,
            &HashMap::new(),
            anon_map,
            &mut repeat_id,
            &HashSet::new(),
        )?;
        analyze_frame(
            &decl.name, &decl.body, &locals, functions, structs, anon_map,
        )?;
    }
    Ok(())
}

/// Seeds a frame's parameters with the representation and kind the body will see.
fn seed_frame_params(
    frame_name: &str,
    params: &[HirParam],
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
    locals: &mut HashMap<String, (u32, WasmType, LocalKind)>,
) {
    let struct_target = frame_name
        .split_once('.')
        .map(|(target, _)| target.to_string());
    for (i, param) in params.iter().enumerate() {
        let ty = functions
            .get(frame_name)
            .and_then(|(_, _, fn_type)| fn_type.params.get(i).copied())
            .unwrap_or_else(|| param_wasm_type(param));
        let kind = match annotated_kind(param.type_annotation.as_ref(), structs) {
            LocalKind::Unknown
                if (param.name == "self" || param.is_self)
                    && struct_target
                        .as_deref()
                        .is_some_and(|s| structs.contains_key(s)) =>
            {
                LocalKind::Struct(struct_target.clone().unwrap_or_default())
            }
            LocalKind::Unknown => functions
                .param_kinds
                .get(frame_name)
                .and_then(|row| row.get(i))
                .cloned()
                .flatten()
                .unwrap_or_else(|| {
                    if ty == WasmType::I32 {
                        LocalKind::String
                    } else {
                        LocalKind::Unknown
                    }
                }),
            other => other,
        };
        locals.insert(param.name.clone(), (i as u32, ty, kind));
    }
}

/// Registers the captures of every closure in `body`, then recurses into each
/// closure body as a frame of its own.
fn analyze_frame(
    frame: &str,
    body: &[HirStmt],
    frame_locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &mut FunctionTable,
    structs: &HashMap<String, StructLayout>,
    anon_map: &HashMap<SourceSpan, String>,
) -> Result<(), WasmCompileError> {
    let mut sites: Vec<ClosureSite> = Vec::new();
    collect_closure_sites(body, anon_map, &mut sites);

    let mut boxed = HashSet::new();
    for site in sites {
        let mut own: HashSet<String> = site.params.iter().map(|p| p.name.clone()).collect();
        own.extend(site.body.iter().filter_map(|stmt| match stmt {
            HirStmt::Let(name, ..) | HirStmt::Var(name, ..) => Some(name.clone()),
            _ => None,
        }));
        let mut names: Vec<String> = free_names_in_body(site.body)
            .into_iter()
            .filter(|name| {
                !own.contains(name)
                    && !functions.contains_key(name)
                    && !functions.module_globals.contains_key(name)
                    && frame_locals.contains_key(name)
            })
            .collect();
        // A nested `fn` may call itself: its own binding arrives through the
        // environment like any other captured name, so recursion reads the record
        // the creation site stored rather than a different one.
        if let Some(binding) = &site.self_binding
            && frame_locals.contains_key(binding)
            && !names.iter().any(|name| name == binding)
        {
            names.push(binding.clone());
        }
        names.sort();
        names.dedup();

        if (site.is_async || site.awaits) && !names.is_empty() {
            // A suspended body resumes with whatever environment the scheduler left
            // in the shared slot, so this backend cannot express it.
            return Err(WasmCompileError::UnsupportedExpr {
                message: format!(
                    "`async fn` closure `{}` captures from the enclosing frame and suspends, \
                     so its environment would not survive the suspension; use --engine=vm",
                    site.name
                ),
                span: site.span,
            });
        }
        let self_name = site
            .self_binding
            .clone()
            .filter(|binding| names.iter().any(|name| name == binding));
        let captured: Vec<(String, WasmType, LocalKind)> = names
            .iter()
            .filter(|name| self_name.as_ref() != Some(*name))
            .map(|name| {
                let (_, ty, kind) = frame_locals[name].clone();
                (name.clone(), ty, kind)
            })
            .collect();
        for name in &names {
            boxed.insert(name.clone());
        }
        // The `fn`'s own name is not a captured cell: the body reads its record
        // from environment slot 0, which the creation site fills.
        if let Some(binding) = &self_name {
            boxed.remove(binding);
        }

        // The closure body's own frame sees its parameters, its captured cells and
        // whatever it declares.
        let mut inner = HashMap::new();
        seed_frame_params(&site.name, site.params, functions, structs, &mut inner);
        for (slot, (name, ty, kind)) in captured.iter().enumerate() {
            inner.insert(
                name.clone(),
                (
                    u32::try_from(slot + 1).unwrap_or(1),
                    *ty,
                    LocalKind::Cell(*ty, Box::new(kind.clone())),
                ),
            );
        }
        if let Some(binding) = &self_name {
            let own_type_idx = functions.get(&site.name).map_or(0, |(_, t, _)| *t);
            inner.insert(
                binding.clone(),
                (0, WasmType::I32, LocalKind::Fn(own_type_idx)),
            );
        }
        let mut declared = Vec::new();
        let mut repeat_id = 0;
        pre_scan_stmts(
            site.body,
            site.params.len(),
            &mut inner,
            &mut declared,
            functions,
            structs,
            &HashMap::new(),
            anon_map,
            &mut repeat_id,
            &HashSet::new(),
        )?;

        functions.captures.insert(site.name.clone(), captured);
        if let Some(binding) = &self_name {
            functions
                .self_binding
                .insert(site.name.clone(), binding.clone());
        }
        analyze_frame(&site.name, site.body, &inner, functions, structs, anon_map)?;
    }
    functions.boxed.insert(frame.to_string(), boxed);
    Ok(())
}

/// One closure creation site, as the frame that creates it sees it.
struct ClosureSite<'a> {
    name: String,
    params: &'a [HirParam],
    body: &'a [HirStmt],
    /// The binding a nested `fn` declares, which its own body may call through.
    self_binding: Option<String>,
    is_async: bool,
    awaits: bool,
    span: SourceSpan,
}

fn collect_closure_sites<'a>(
    body: &'a [HirStmt],
    anon_map: &HashMap<SourceSpan, String>,
    out: &mut Vec<ClosureSite<'a>>,
) {
    fn walk_expr<'a>(
        expr: &'a HirExpr,
        anon_map: &HashMap<SourceSpan, String>,
        out: &mut Vec<ClosureSite<'a>>,
    ) {
        match expr {
            HirExpr::Fn(func_expr) => {
                if let Some(name) = anon_map.get(&func_expr.span) {
                    // An async closure is emitted under the body's own name, which is
                    // what `compile_function_body` is asked for.
                    let name = if func_expr.is_async {
                        format!("__async_body_{name}")
                    } else {
                        name.clone()
                    };
                    out.push(ClosureSite {
                        name,
                        params: &func_expr.params,
                        body: &func_expr.body,
                        self_binding: None,
                        is_async: func_expr.is_async,
                        awaits: body_awaits(&func_expr.body),
                        span: func_expr.span,
                    });
                }
            }
            HirExpr::Unary(_, inner, _)
            | HirExpr::Dot(inner, _, _)
            | HirExpr::QuestionDot(inner, _, _)
            | HirExpr::Await(inner, _)
            | HirExpr::Try(inner, _) => walk_expr(inner, anon_map, out),
            HirExpr::Binary(_, left, right, _) | HirExpr::OrElse(left, right, _) => {
                walk_expr(left, anon_map, out);
                walk_expr(right, anon_map, out);
            }
            HirExpr::Call(callee, args, _) => {
                walk_expr(callee, anon_map, out);
                for arg in args {
                    walk_expr(&arg.value, anon_map, out);
                }
            }
            HirExpr::Index(target, index, _) => {
                walk_expr(target, anon_map, out);
                walk_expr(index, anon_map, out);
            }
            HirExpr::List(items, _) => {
                for item in items {
                    walk_expr(item, anon_map, out);
                }
            }
            HirExpr::Dict(entries, _) => {
                for (key, value) in entries {
                    walk_expr(key, anon_map, out);
                    walk_expr(value, anon_map, out);
                }
            }
            HirExpr::Construct(_, fields, _) => {
                for (_, value) in fields {
                    walk_expr(value, anon_map, out);
                }
            }
            HirExpr::If(condition, then_value, else_value, _) => {
                walk_expr(condition, anon_map, out);
                walk_expr(then_value, anon_map, out);
                walk_expr(else_value, anon_map, out);
            }
            HirExpr::With(base, fields, _) => {
                walk_expr(base, anon_map, out);
                for (_, value) in fields {
                    walk_expr(value, anon_map, out);
                }
            }
            HirExpr::Literal(..) | HirExpr::Identifier(..) => {}
        }
    }

    fn walk_stmts<'a>(
        stmts: &'a [HirStmt],
        anon_map: &HashMap<SourceSpan, String>,
        out: &mut Vec<ClosureSite<'a>>,
    ) {
        for stmt in stmts {
            match stmt {
                HirStmt::Let(_, expr, _) | HirStmt::Var(_, expr, _) | HirStmt::Expr(expr) => {
                    walk_expr(expr, anon_map, out);
                }
                HirStmt::Assign(target, value, _)
                | HirStmt::CompoundAssign(_, target, value, _) => {
                    walk_expr(target, anon_map, out);
                    walk_expr(value, anon_map, out);
                }
                HirStmt::If(if_stmt) => {
                    walk_expr(&if_stmt.condition, anon_map, out);
                    walk_stmts(&if_stmt.then_branch, anon_map, out);
                    for (condition, branch) in &if_stmt.elif_branches {
                        walk_expr(condition, anon_map, out);
                        walk_stmts(branch, anon_map, out);
                    }
                    if let Some(else_branch) = &if_stmt.else_branch {
                        walk_stmts(else_branch, anon_map, out);
                    }
                }
                HirStmt::While(condition, loop_body, _) => {
                    walk_expr(condition, anon_map, out);
                    walk_stmts(loop_body, anon_map, out);
                }
                HirStmt::Loop(loop_body, _) | HirStmt::AwaitDo(loop_body, _) => {
                    walk_stmts(loop_body, anon_map, out);
                }
                HirStmt::Repeat(count, _, loop_body, _) => {
                    walk_expr(count, anon_map, out);
                    walk_stmts(loop_body, anon_map, out);
                }
                HirStmt::Each(_, iterable, loop_body, _) => {
                    walk_expr(iterable, anon_map, out);
                    walk_stmts(loop_body, anon_map, out);
                }
                HirStmt::Return(Some(expr), _) | HirStmt::Fail(expr, _) => {
                    walk_expr(expr, anon_map, out);
                }
                HirStmt::Attempt(attempt) => {
                    walk_stmts(&attempt.body, anon_map, out);
                    walk_stmts(&attempt.handler, anon_map, out);
                }
                HirStmt::Match(match_stmt) => {
                    walk_expr(&match_stmt.target, anon_map, out);
                    for arm in &match_stmt.when_arms {
                        walk_stmts(&arm.body, anon_map, out);
                    }
                    if let Some(else_arm) = &match_stmt.else_arm {
                        walk_stmts(else_arm, anon_map, out);
                    }
                }
                HirStmt::FnDecl(decl) => {
                    if let Some(name) = anon_map.get(&decl.span) {
                        let name = if decl.is_async {
                            format!("__async_body_{name}")
                        } else {
                            name.clone()
                        };
                        out.push(ClosureSite {
                            name,
                            params: &decl.params,
                            body: &decl.body,
                            self_binding: Some(decl.name.clone()),
                            is_async: decl.is_async,
                            awaits: body_awaits(&decl.body),
                            span: decl.span,
                        });
                    }
                }
                HirStmt::Break(_) | HirStmt::Continue(_) | HirStmt::Return(None, _) => {}
            }
        }
    }

    walk_stmts(body, anon_map, out);
}

/// Whether a body suspends at an `await`.
fn body_awaits(body: &[HirStmt]) -> bool {
    fn expr_awaits(expr: &HirExpr) -> bool {
        let mut found = false;
        visit_expr(expr, &mut |e| {
            if matches!(e, HirExpr::Await(..)) {
                found = true;
            }
        });
        found
    }

    fn stmts_await(stmts: &[HirStmt]) -> bool {
        stmts.iter().any(|stmt| match stmt {
            HirStmt::Expr(e) | HirStmt::Let(_, e, _) | HirStmt::Var(_, e, _) => expr_awaits(e),
            HirStmt::Return(Some(e), _) | HirStmt::Fail(e, _) => expr_awaits(e),
            HirStmt::Assign(t, e, _) | HirStmt::CompoundAssign(_, t, e, _) => {
                expr_awaits(t) || expr_awaits(e)
            }
            HirStmt::If(s) => {
                expr_awaits(&s.condition)
                    || stmts_await(&s.then_branch)
                    || s.elif_branches
                        .iter()
                        .any(|(c, b)| expr_awaits(c) || stmts_await(b))
                    || s.else_branch.as_ref().is_some_and(|b| stmts_await(b))
            }
            HirStmt::While(c, b, _) => expr_awaits(c) || stmts_await(b),
            HirStmt::Loop(..) | HirStmt::AwaitDo(..) => true,
            HirStmt::Repeat(c, _, b, _) => expr_awaits(c) || stmts_await(b),
            HirStmt::Each(_, it, b, _) => expr_awaits(it) || stmts_await(b),
            HirStmt::Attempt(a) => stmts_await(&a.body) || stmts_await(&a.handler),
            HirStmt::Match(m) => {
                expr_awaits(&m.target)
                    || m.when_arms.iter().any(|arm| stmts_await(&arm.body))
                    || m.else_arm.as_ref().is_some_and(|b| stmts_await(b))
            }
            _ => false,
        })
    }

    stmts_await(body)
}

/// Calls `visit` on every expression inside `expr`, including nested ones.
fn visit_expr(expr: &HirExpr, visit: &mut impl FnMut(&HirExpr)) {
    visit(expr);
    match expr {
        HirExpr::Unary(_, inner, _)
        | HirExpr::Dot(inner, _, _)
        | HirExpr::QuestionDot(inner, _, _)
        | HirExpr::Await(inner, _)
        | HirExpr::Try(inner, _) => visit_expr(inner, visit),
        HirExpr::Binary(_, left, right, _) | HirExpr::OrElse(left, right, _) => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        HirExpr::Call(callee, args, _) => {
            visit_expr(callee, visit);
            for arg in args {
                visit_expr(&arg.value, visit);
            }
        }
        HirExpr::Index(target, index, _) => {
            visit_expr(target, visit);
            visit_expr(index, visit);
        }
        HirExpr::List(items, _) => {
            for item in items {
                visit_expr(item, visit);
            }
        }
        HirExpr::Dict(entries, _) => {
            for (key, value) in entries {
                visit_expr(key, visit);
                visit_expr(value, visit);
            }
        }
        HirExpr::Construct(_, fields, _) => {
            for (_, value) in fields {
                visit_expr(value, visit);
            }
        }
        HirExpr::If(condition, then_value, else_value, _) => {
            visit_expr(condition, visit);
            visit_expr(then_value, visit);
            visit_expr(else_value, visit);
        }
        HirExpr::With(base, fields, _) => {
            visit_expr(base, visit);
            for (_, value) in fields {
                visit_expr(value, visit);
            }
        }
        HirExpr::Fn(_) | HirExpr::Literal(..) | HirExpr::Identifier(..) => {}
    }
}

/// Compiles a single function's body into a WebAssembly `Function`.
#[allow(clippy::too_many_arguments)]
fn compile_function_body(
    func_name: &str,
    params: &[HirParam],
    param_types: &[WasmType],
    return_type: Option<WasmType>,
    own_type_idx: u32,
    body: &[HirStmt],
    functions: &FunctionTable,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
) -> Result<Function, WasmCompileError> {
    let mut locals: HashMap<String, (u32, WasmType, LocalKind)> = HashMap::new();
    let mut declared_locals: Vec<WasmType> = Vec::new();

    // The body's own failure propagation needs the result type: an expression-level
    // `?` that unwinds out of the function must leave a value of that type.
    let async_helpers = AsyncHelpers {
        function_return: return_type,
        ..async_helpers
    };

    let struct_target = if func_name.contains('.') {
        func_name.split('.').next()
    } else {
        None
    };

    // Map parameters to locals 0..params.len()
    for (i, param) in params.iter().enumerate() {
        let ty = param_types
            .get(i)
            .copied()
            .unwrap_or_else(|| param_wasm_type(param));
        // The representation decides the semantic kind when there is no
        // annotation: a parameter the call sites pass as a pointer holds a
        // `String` (or another heap value), not a number.
        let kind = match annotated_kind(param.type_annotation.as_ref(), structs) {
            LocalKind::Unknown
                if (param.name == "self" || param.is_self)
                    && struct_target.is_some_and(|s| structs.contains_key(s)) =>
            {
                LocalKind::Struct(struct_target.unwrap().to_string())
            }
            // An unannotated parameter keeps the kind the call sites revealed. The
            // representation only says `i32`, which a String, a List, a Dict and a
            // struct all share.
            LocalKind::Unknown => functions
                .param_kinds
                .get(func_name)
                .and_then(|row| row.get(i))
                .cloned()
                .flatten()
                .unwrap_or_else(|| {
                    if ty == WasmType::I32 {
                        LocalKind::String
                    } else {
                        LocalKind::Unknown
                    }
                }),
            other => other,
        };
        locals.insert(param.name.clone(), (i as u32, ty, kind));
    }

    // Allocate 8 helper scratch locals for struct construction nesting
    for d in 0..8 {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            format!("__struct_temp_{d}"),
            (idx, WasmType::I32, LocalKind::Int),
        );
    }

    // Allocate 8 helper scratch locals for call nesting
    for d in 0..8 {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            format!("__call_temp_{d}"),
            (idx, WasmType::I32, LocalKind::Int),
        );
    }

    // Scratch locals for the `math` helpers. Those bodies stage `f64` operands
    // (`round`, `pow`) and `i64` intermediates, so they need their own slots:
    // reusing an `i32` scratch local makes the module invalid, not merely wrong.
    for (prefix, ty) in [
        ("__f64_temp_", WasmType::F64),
        ("__i64_temp_", WasmType::I64),
        ("__i32_temp_", WasmType::I32),
    ] {
        for d in 0..8 {
            let idx = (params.len() + declared_locals.len()) as u32;
            declared_locals.push(ty);
            locals.insert(format!("{prefix}{d}"), (idx, ty, LocalKind::Unknown));
        }
    }

    // Allocate 8 helper scratch locals for list literal construction nesting
    for d in 0..8 {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            format!("__list_temp_{d}"),
            (idx, WasmType::I32, LocalKind::Int),
        );
    }

    // Allocate 8 helper scratch i64 locals for `or_else` primary value staging
    for d in 0..8 {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I64);
        locals.insert(
            format!("__or_else_temp_{d}"),
            (idx, WasmType::I64, LocalKind::Int),
        );
    }

    // Allocate 8 helper scratch locals for dict literal construction nesting
    for d in 0..8 {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            format!("__dict_temp_{d}"),
            (idx, WasmType::I32, LocalKind::Int),
        );
    }

    let dot_temp_idx = (params.len() + declared_locals.len()) as u32;
    declared_locals.push(WasmType::I32);
    locals.insert(
        "__dot_temp".to_string(),
        (dot_temp_idx, WasmType::I32, LocalKind::Int),
    );

    // Handle of the list a group or join is built on, and the list it produces.
    for name in ["__join_out", "__join_result"] {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(name.to_string(), (idx, WasmType::I32, LocalKind::Int));
    }

    // Best result and its elapsed virtual time while scanning a `task.race` list.
    for name in [
        "__race_best",
        "__race_ticks",
        "__race_value",
        "__race_elapsed",
    ] {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I64);
        locals.insert(name.to_string(), (idx, WasmType::I64, LocalKind::Int));
    }

    // Dedicated staging for a guarded write's previous value. The generic scratch
    // pool is reused by every nested expression, and the value has to survive until
    // the boundary check.
    let journal_prev_idx = (params.len() + declared_locals.len()) as u32;
    declared_locals.push(WasmType::I64);
    locals.insert(
        "__journal_prev".to_string(),
        (journal_prev_idx, WasmType::I64, LocalKind::Unknown),
    );

    // Scratch for closure calls and closure creation, keyed by nesting depth. The
    // environment pointer is saved before a call and restored after it, and the
    // result is staged per representation so restoring does not clobber it.
    for d in 0..8 {
        for (prefix, ty) in [
            ("__env_save_", WasmType::I32),
            ("__env_ret_i32_", WasmType::I32),
            ("__env_ret_i64_", WasmType::I64),
            ("__env_ret_f64_", WasmType::F64),
            ("__env_new_", WasmType::I32),
            ("__rec_new_", WasmType::I32),
            // Staging for a value being moved into a fresh cell: the cell has to
            // be allocated between computing the value and storing it.
            ("__cell_val_i32_", WasmType::I32),
            ("__cell_val_i64_", WasmType::I64),
            ("__cell_val_f64_", WasmType::F64),
            // Result-kind tag of a call whose callee kind is not known statically.
            ("__dyn_kind_", WasmType::I32),
            // Staged container and position of an indexed read, so a negative
            // position can be counted from the end.
            ("__index_container_", WasmType::I32),
            ("__index_value_", WasmType::I32),
        ] {
            let idx = (params.len() + declared_locals.len()) as u32;
            declared_locals.push(ty);
            locals.insert(format!("{prefix}{d}"), (idx, ty, LocalKind::Unknown));
        }
    }

    // Pre-scan pass to register all local variable declarations (let/var/repeat)
    let mut pre_scan_repeat_id = 0;
    let no_boxed = HashSet::new();
    let boxed = functions.boxed.get(func_name).unwrap_or(&no_boxed);
    pre_scan_stmts(
        body,
        params.len(),
        &mut locals,
        &mut declared_locals,
        functions,
        structs,
        table_indices,
        anon_map,
        &mut pre_scan_repeat_id,
        boxed,
    )?;

    // A module binding declared by the entry script lives in its global, not in a
    // frame local. The pre-scan cannot know which scope it is scanning, so the
    // promotion happens here, once, for the entry script only: a function that
    // declares its own `let` of the same name still shadows into a local.
    if func_name == "__top_level__" {
        for name in functions.module_globals.keys() {
            locals.remove(name);
        }
    }

    // A closure frame: captured cells arrive through the environment the creation
    // site built, and a nested `fn` reads its own record from slot 0.
    let self_binding = functions.self_binding.get(func_name).cloned();
    if let Some(binding) = &self_binding {
        let idx = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            binding.clone(),
            (idx, WasmType::I32, LocalKind::Fn(own_type_idx)),
        );
    }
    let captures = functions
        .captures
        .get(func_name)
        .cloned()
        .unwrap_or_default();
    let mut capture_seeds: Vec<(u32, usize)> = Vec::with_capacity(captures.len());
    for (i, (name, ty, kind)) in captures.iter().enumerate() {
        let slot = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            name.clone(),
            (
                slot,
                WasmType::I32,
                LocalKind::Cell(*ty, Box::new(kind.clone())),
            ),
        );
        capture_seeds.push((slot, i));
    }

    // A captured parameter keeps the function's signature slot, so the frame boxes
    // it once at entry and reads and writes go through the cell from then on.
    let mut boxed_param_seeds: Vec<(u32, u32, WasmType)> = Vec::new();
    for (i, param) in params.iter().enumerate() {
        if !boxed.contains(&param.name) {
            continue;
        }
        let Some((_, param_ty, kind)) = locals.get(&param.name).cloned() else {
            continue;
        };
        if matches!(kind, LocalKind::Cell(..)) {
            continue;
        }
        let slot = (params.len() + declared_locals.len()) as u32;
        declared_locals.push(WasmType::I32);
        locals.insert(
            param.name.clone(),
            (
                slot,
                WasmType::I32,
                LocalKind::Cell(param_ty, Box::new(kind)),
            ),
        );
        boxed_param_seeds.push((slot, i as u32, param_ty));
    }

    // Build the Wasm function with its locals declaration
    let locals_spec = compress_locals(&declared_locals);
    let mut func = Function::new(locals_spec);
    // The predicate reads the state; verifying it would recurse forever.
    let async_helpers = if func_name.ends_with(".invariant") {
        AsyncHelpers {
            suppress_boundary: true,
            ..async_helpers
        }
    } else if func_name.ends_with(".init") {
        AsyncHelpers {
            constructing_type: true,
            ..async_helpers
        }
    } else {
        async_helpers
    };
    let mut control_stack: Vec<ControlFrame> = Vec::new();
    let mut emit_repeat_id = 0;

    // Seed the closure frame from the environment the caller installed.
    if let Some(binding) = &self_binding {
        let (slot, _, _) = locals[binding];
        func.instruction(&Instruction::GlobalGet(async_helpers.env_global));
        func.instruction(&Instruction::I32Load(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        }));
        func.instruction(&Instruction::LocalSet(slot));
    }
    for (slot, i) in &capture_seeds {
        func.instruction(&Instruction::GlobalGet(async_helpers.env_global));
        func.instruction(&Instruction::I32Load(MemArg {
            offset: (4 * (usize::from(self_binding.is_some()) + *i)) as u64,
            align: 2,
            memory_index: 0,
        }));
        func.instruction(&Instruction::LocalSet(*slot));
    }
    for (slot, param_slot, ty) in &boxed_param_seeds {
        func.instruction(&Instruction::I32Const(8));
        func.instruction(&Instruction::Call(alloc_func_idx));
        func.instruction(&Instruction::LocalSet(*slot));
        func.instruction(&Instruction::LocalGet(*slot));
        func.instruction(&Instruction::LocalGet(*param_slot));
        emit_mem_store(&mut func, *ty, 3);
    }

    // Every mutating function owns its mutation journal: an entry left by the
    // caller must not be restored by this boundary. The read-only `invariant`
    // predicate is exempt, or checking it would wipe the journal it is guarding.
    // `init` assigns the fields that make the invariant true, so it cannot be
    // verified until the construction site has run it; `invariant` is the check
    // itself and must not recurse into it.
    let owns_journal = func_name != "__top_level__"
        && !func_name.ends_with(".invariant")
        && !func_name.ends_with(".init");
    if owns_journal {
        for slot in [async_helpers.journal, async_helpers.journal2] {
            func.instruction(&Instruction::I32Const(0));
            func.instruction(&Instruction::GlobalSet(slot.live));
        }
    }

    let terminated = compile_stmts(
        body,
        &mut func,
        &locals,
        functions,
        &mut control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        func_name == "__top_level__",
        &mut emit_repeat_id,
        0,
        0,
    )?;

    // A function body is a stable mutable boundary: canon validates the invariant
    // of every instance the operation touched once the body reaches its end, and a
    // violation restores each journaled field before the failure propagates.
    if owns_journal {
        let journal = async_helpers.journal;
        let journal2 = async_helpers.journal2;
        for param in params {
            if !param.is_mut {
                continue;
            }
            let Some((slot, _, kind)) = locals.get(&param.name) else {
                continue;
            };
            let LocalKind::Struct(type_name) = kind else {
                continue;
            };
            if !functions.invariant_types.contains(type_name) {
                continue;
            }
            let invariant_name = format!("{type_name}.invariant");
            let Some(&(inv_idx, _, _)) = functions.get(&invariant_name) else {
                continue;
            };
            func.instruction(&Instruction::LocalGet(*slot));
            func.instruction(&Instruction::Call(inv_idx));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Empty));
            validator_restore(&mut func, journal, journal2);
            validator_message(
                &mut func,
                functions,
                static_strings,
                type_name,
                async_helpers.fail_globals,
            );
            func.instruction(&Instruction::End);
        }
    }

    // Ensure valid Wasm block termination
    if !terminated && let Some(ret_ty) = return_type {
        match ret_ty {
            WasmType::I64 => {
                func.instruction(&Instruction::I64Const(0));
            }
            WasmType::F64 => {
                func.instruction(&Instruction::F64Const(0.0.into()));
            }
            WasmType::I32 => {
                func.instruction(&Instruction::I32Const(0));
            }
        }
    }

    func.instruction(&Instruction::End);
    Ok(func)
}

/// Emits the invariant check for every guarded instance the frame holds.
///
/// A boundary that is not the body's end — a `return` inside a loop, say — has to
/// validate before it leaves, or a caller would observe a state canon forbids.
fn emit_boundary_checks(
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    static_strings: &HashMap<String, i32>,
    async_helpers: AsyncHelpers,
    enabled: bool,
) {
    if !enabled {
        return;
    }
    let journal = async_helpers.journal;
    let journal2 = async_helpers.journal2;
    let mut seen: Vec<&String> = Vec::new();
    for (name, (slot, _, kind)) in locals {
        let LocalKind::Struct(type_name) = kind else {
            continue;
        };
        if !functions.invariant_types.contains(type_name) || seen.contains(&type_name) {
            continue;
        }
        seen.push(type_name);
        // A boundary only validates an instance this frame actually mutated; the
        // journal is the record of that.
        let invariant_name = format!("{type_name}.invariant");
        if let Some(&(inv_idx, _, _)) = functions.get(&invariant_name) {
            let _ = name;
            func.instruction(&Instruction::LocalGet(*slot));
            func.instruction(&Instruction::Call(inv_idx));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Empty));
            validator_restore(func, journal, journal2);
            validator_message(
                func,
                functions,
                static_strings,
                type_name,
                async_helpers.fail_globals,
            );
            func.instruction(&Instruction::End);
        }
    }
}

/// Emits the restore of both journal slots.
fn validator_restore(func: &mut Function, journal: JournalGlobals, journal2: JournalGlobals) {
    for slot in [journal, journal2] {
        func.instruction(&Instruction::GlobalGet(slot.live));
        func.instruction(&Instruction::If(BlockType::Empty));
        func.instruction(&Instruction::GlobalGet(slot.instance));
        func.instruction(&Instruction::GlobalGet(slot.offset));
        func.instruction(&Instruction::I32Add);
        func.instruction(&Instruction::GlobalGet(slot.value));
        func.instruction(&Instruction::I64Store(MemArg {
            offset: 0,
            align: 3,
            memory_index: 0,
        }));
        func.instruction(&Instruction::I32Const(0));
        func.instruction(&Instruction::GlobalSet(slot.live));
        func.instruction(&Instruction::End);
    }
}

/// Emits the failure message a violated `invariant()` reports.
fn validator_message(
    func: &mut Function,
    functions: &FunctionTable,
    static_strings: &HashMap<String, i32>,
    type_name: &str,
    fail_globals: FailureGlobals,
) {
    let (concat_idx, _, _) = functions["__aipo_str_concat"];
    func.instruction(&Instruction::I32Const(
        static_strings
            .get(INVARIANT_PREFIX)
            .copied()
            .unwrap_or_default(),
    ));
    func.instruction(&Instruction::I32Const(
        static_strings.get(type_name).copied().unwrap_or_default(),
    ));
    func.instruction(&Instruction::Call(concat_idx));
    func.instruction(&Instruction::I32Const(
        static_strings
            .get(INVARIANT_SUFFIX)
            .copied()
            .unwrap_or_default(),
    ));
    func.instruction(&Instruction::Call(concat_idx));
    func.instruction(&Instruction::GlobalSet(fail_globals.message_idx));
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::GlobalSet(fail_globals.status_idx));
}

/// Compiles a slice of statements into a WebAssembly `Function`.
#[allow(clippy::too_many_arguments)]
fn compile_stmts(
    stmts: &[HirStmt],
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    is_top_level: bool,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<bool, WasmCompileError> {
    let mut terminated = false;
    let stmt_count = stmts.len();

    for (idx, stmt) in stmts.iter().enumerate() {
        let is_last = idx + 1 == stmt_count;
        match stmt {
            HirStmt::Let(name, init_expr, _) | HirStmt::Var(name, init_expr, _) => {
                // A module binding lives in its global; assigning here keeps the
                // declaration as the single place the initial value is produced, so a
                // function can never observe a half-initialized module.
                if let Some(&(global_idx, global_ty, _)) = functions.module_globals.get(name)
                    && !locals.contains_key(name)
                {
                    let expr_ty = compile_expr(
                        init_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, expr_ty, global_ty);
                    func.instruction(&Instruction::GlobalSet(global_idx));
                    emit_stmt_failure_check(
                        func,
                        control_stack,
                        async_helpers.fail_globals,
                        return_type,
                        stmt,
                    );
                    continue;
                }
                let (local_idx, local_ty, ref local_kind) = locals[name];
                // A captured binding lives in a shared cell, so the declaration makes
                // the cell and writes the initial value through it.
                if let LocalKind::Cell(value_ty, _) = local_kind {
                    let value_ty = *value_ty;
                    func.instruction(&Instruction::I32Const(8));
                    func.instruction(&Instruction::Call(alloc_func_idx));
                    func.instruction(&Instruction::LocalSet(local_idx));
                    func.instruction(&Instruction::LocalGet(local_idx));
                    let expr_ty = compile_expr(
                        init_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, expr_ty, value_ty);
                    emit_mem_store(func, value_ty, 3);
                    emit_stmt_failure_check(
                        func,
                        control_stack,
                        async_helpers.fail_globals,
                        return_type,
                        stmt,
                    );
                    continue;
                }
                let expr_ty = compile_expr(
                    init_expr,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, expr_ty, local_ty);
                func.instruction(&Instruction::LocalSet(local_idx));
            }
            HirStmt::Assign(target, expr, span) => match target {
                HirExpr::Identifier(name, _) => {
                    if let Some(&(local_idx, target_ty, ref target_kind)) = locals.get(name) {
                        if let LocalKind::Cell(value_ty, _) = target_kind {
                            let value_ty = *value_ty;
                            func.instruction(&Instruction::LocalGet(local_idx));
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, expr_ty, value_ty);
                            emit_mem_store(func, value_ty, 3);
                        } else {
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, expr_ty, target_ty);
                            func.instruction(&Instruction::LocalSet(local_idx));
                        }
                    } else if let Some(&(global_idx, global_ty, _)) =
                        functions.module_globals.get(name)
                    {
                        // A module binding is shared with every function that names
                        // it, so the write goes to the one storage cell both sides use.
                        let expr_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, expr_ty, global_ty);
                        func.instruction(&Instruction::GlobalSet(global_idx));
                    } else {
                        // Approximation: unknown/captured assignment target is a no-op.
                        let _ = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        );
                        func.instruction(&Instruction::Drop);
                    }
                }
                HirExpr::Dot(receiver, field_name, _) => {
                    // A module binding lives in a global, so its kind comes from the
                    // module table rather than from `locals`.
                    let receiver_struct_name = match &**receiver {
                        HirExpr::Identifier(name, _) => locals
                            .get(name)
                            .and_then(|(_, _, kind)| match kind {
                                LocalKind::Struct(s_name) => Some(s_name.clone()),
                                _ => None,
                            })
                            .or_else(|| {
                                functions.module_globals.get(name).and_then(|(_, _, kind)| {
                                    match kind {
                                        LocalKind::Struct(s_name) => Some(s_name.clone()),
                                        _ => None,
                                    }
                                })
                            }),
                        _ => None,
                    };
                    let receiver_struct_name = receiver_struct_name.as_deref();
                    let field_info = if let Some(s_name) = receiver_struct_name {
                        structs
                            .get(s_name)
                            .and_then(|s| s.fields.get(field_name).copied())
                    } else {
                        structs
                            .values()
                            .find_map(|s| s.fields.get(field_name).copied())
                    };

                    if let Some((field_offset, field_ty)) = field_info {
                        let instance_slot = locals["__dot_temp"].0;
                        // Inside a function the write is provisional: the boundary is
                        // the call, so the entry value is journaled here and restored
                        // only if the boundary check fails.
                        let r_ty = compile_expr(
                            receiver,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        // Keep the instance for the invariant check after the store,
                        // and stage the previous value so a violation can restore it.
                        func.instruction(&Instruction::LocalTee(instance_slot));
                        // A dedicated staging slot: the guard against clobbering is
                        // that the value is read back through the journal, not through
                        // the scratch pool.
                        func.instruction(&Instruction::LocalGet(instance_slot));
                        match field_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::I64ReinterpretF64);
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 2,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::I64ExtendI32U);
                            }
                            WasmType::I64 => {
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                        }
                        func.instruction(&Instruction::LocalSet(locals["__journal_prev"].0));
                        let journal = async_helpers.journal;
                        let journal2 = async_helpers.journal2;
                        // Journal the entry value before the store replaces it. A
                        // guarded write inside a function is provisional until the call
                        // boundary verifies it, and a violation restores this value.
                        if !is_top_level
                            && !async_helpers.constructing_type
                            && receiver_struct_name
                                .is_some_and(|name| functions.invariant_types.contains(name))
                        {
                            // Slot 1 keeps the first instance; a different instance
                            // takes slot 2, so a two-instance operation can restore
                            // both.
                            func.instruction(&Instruction::GlobalGet(journal.live));
                            func.instruction(&Instruction::If(BlockType::Empty));
                            func.instruction(&Instruction::GlobalGet(journal.instance));
                            func.instruction(&Instruction::LocalGet(instance_slot));
                            func.instruction(&Instruction::I32Ne);
                            func.instruction(&Instruction::If(BlockType::Empty));
                            func.instruction(&Instruction::LocalGet(instance_slot));
                            func.instruction(&Instruction::GlobalSet(journal2.instance));
                            func.instruction(&Instruction::I32Const(field_offset as i32));
                            func.instruction(&Instruction::GlobalSet(journal2.offset));
                            func.instruction(&Instruction::LocalGet(locals["__journal_prev"].0));
                            func.instruction(&Instruction::GlobalSet(journal2.value));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::GlobalSet(journal2.live));
                            func.instruction(&Instruction::End);
                            // The first instance keeps slot 1; only a fresh journal
                            // stores there.
                            func.instruction(&Instruction::Else);
                            func.instruction(&Instruction::LocalGet(instance_slot));
                            func.instruction(&Instruction::GlobalSet(journal.instance));
                            func.instruction(&Instruction::I32Const(field_offset as i32));
                            func.instruction(&Instruction::GlobalSet(journal.offset));
                            func.instruction(&Instruction::LocalGet(locals["__journal_prev"].0));
                            func.instruction(&Instruction::GlobalSet(journal.value));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::GlobalSet(journal.live));
                            func.instruction(&Instruction::End);
                        }
                        let val_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, val_ty, field_ty);
                        match field_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 2,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I64 => {
                                func.instruction(&Instruction::I64Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                        }

                        // A write to a guarded type is a stable boundary of its own in
                        // the entry script, so the invariant is verified right away and
                        // a violation raises a recoverable failure. Inside a function
                        // the boundary is the whole operation, which `compile_stmts`
                        // verifies when the body finishes, so a transient state is
                        // allowed here.
                        if is_top_level && let Some(s_name) = receiver_struct_name {
                            // Journal the entry before checking, so the restore path
                            // has the value the field held. The instance is re-read
                            // from its slot because compiling the value may have
                            // reused the scratch it was staged in.
                            let journal = async_helpers.journal;
                            func.instruction(&Instruction::LocalGet(instance_slot));
                            func.instruction(&Instruction::GlobalSet(journal.instance));
                            func.instruction(&Instruction::I32Const(field_offset as i32));
                            func.instruction(&Instruction::GlobalSet(journal.offset));
                            // The pre-write value was staged before the store; reuse it
                            // instead of re-reading the field, which now holds the new
                            // value.
                            func.instruction(&Instruction::LocalGet(locals["__journal_prev"].0));
                            func.instruction(&Instruction::GlobalSet(journal.value));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::GlobalSet(journal.live));
                            let invariant_name = format!("{s_name}.invariant");
                            if let Some(&(inv_idx, _, _)) = functions.get(&invariant_name) {
                                func.instruction(&Instruction::LocalGet(instance_slot));
                                func.instruction(&Instruction::Call(inv_idx));
                                func.instruction(&Instruction::I32Eqz);
                                func.instruction(&Instruction::If(BlockType::Empty));
                                // Report the same message the VM produces, then unwind
                                // to the nearest handler.
                                let (concat_idx, _, _) = functions["__aipo_str_concat"];
                                func.instruction(&Instruction::I32Const(
                                    static_strings
                                        .get(INVARIANT_PREFIX)
                                        .copied()
                                        .unwrap_or_default(),
                                ));
                                func.instruction(&Instruction::I32Const(
                                    static_strings.get(s_name).copied().unwrap_or_default(),
                                ));
                                func.instruction(&Instruction::Call(concat_idx));
                                func.instruction(&Instruction::I32Const(
                                    static_strings
                                        .get(INVARIANT_SUFFIX)
                                        .copied()
                                        .unwrap_or_default(),
                                ));
                                func.instruction(&Instruction::Call(concat_idx));
                                func.instruction(&Instruction::GlobalSet(
                                    async_helpers.fail_globals.message_idx,
                                ));
                                func.instruction(&Instruction::I32Const(1));
                                func.instruction(&Instruction::GlobalSet(
                                    async_helpers.fail_globals.status_idx,
                                ));
                                // Canon restores the entry value of every field the
                                // operation touched before the failure propagates.
                                func.instruction(&Instruction::LocalGet(instance_slot));
                                match field_ty {
                                    WasmType::F64 => {
                                        func.instruction(&Instruction::GlobalGet(journal.value));
                                        func.instruction(&Instruction::F64ReinterpretI64);
                                        func.instruction(&Instruction::F64Store(MemArg {
                                            offset: field_offset as u64,
                                            align: 3,
                                            memory_index: 0,
                                        }));
                                    }
                                    WasmType::I32 => {
                                        func.instruction(&Instruction::GlobalGet(journal.value));
                                        func.instruction(&Instruction::I32WrapI64);
                                        func.instruction(&Instruction::I32Store(MemArg {
                                            offset: field_offset as u64,
                                            align: 2,
                                            memory_index: 0,
                                        }));
                                    }
                                    WasmType::I64 => {
                                        func.instruction(&Instruction::GlobalGet(journal.value));
                                        func.instruction(&Instruction::I64Store(MemArg {
                                            offset: field_offset as u64,
                                            align: 3,
                                            memory_index: 0,
                                        }));
                                    }
                                }
                                func.instruction(&Instruction::I32Const(0));
                                func.instruction(&Instruction::GlobalSet(journal.live));
                                // Setting the status flag is not enough: the statement
                                // still runs. Canon unwinds to the nearest `attempt`
                                // handler as soon as the invariant fails, so the branch
                                // is emitted here. `emit_failure_check` would branch one
                                // frame short: this code already sits inside the
                                // invariant `If`, which that helper does not know about.
                                if control_stack
                                    .iter()
                                    .rev()
                                    .any(|frame| *frame == ControlFrame::AttemptHandler)
                                {
                                    func.instruction(&Instruction::Br(1));
                                }
                                func.instruction(&Instruction::End);
                            }
                        }
                    } else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: format!("unknown field `{field_name}` on struct"),
                            span: *span,
                        });
                    }
                }
                HirExpr::Index(target_coll, index, _) => {
                    let coll_kind =
                        infer_expr_kind(target_coll, locals, functions, table_indices, anon_map);
                    if matches!(coll_kind, LocalKind::Dict(..)) {
                        let (dict_set_idx, _, _) = functions["__aipo_dict_set"];
                        let (string_hash_idx, _, _) = functions["__aipo_string_hash"];

                        let c_ty = compile_expr(
                            target_coll,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, c_ty, WasmType::I32);

                        let _ = (string_hash_idx,);
                        compile_dict_key_pair(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;

                        let val_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_to_abi(func, val_ty);
                        func.instruction(&Instruction::Call(dict_set_idx));
                        func.instruction(&Instruction::Drop);
                    } else if matches!(coll_kind, LocalKind::Bytes) {
                        let (bytes_set_idx, _, _) = functions["__aipo_bytes_set"];
                        let c_ty = compile_expr(
                            target_coll,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, c_ty, WasmType::I32);

                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I32);

                        let val_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, val_ty, WasmType::I64);
                        func.instruction(&Instruction::Call(bytes_set_idx));
                        func.instruction(&Instruction::Drop);
                    } else {
                        let (list_set_idx, _, _) = functions["__aipo_list_set"];
                        let c_ty = compile_expr(
                            target_coll,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, c_ty, WasmType::I32);

                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I32);

                        let val_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_to_abi(func, val_ty);
                        func.instruction(&Instruction::Call(list_set_idx));
                        func.instruction(&Instruction::Drop);
                    }
                }
                _ => {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: "unsupported assignment target in Wasm backend".into(),
                        span: *span,
                    });
                }
            },
            HirStmt::CompoundAssign(op, target, expr, span) => match target {
                HirExpr::Identifier(name, _) => {
                    if let Some(&(local_idx, target_ty, ref target_kind)) = locals.get(name) {
                        if let LocalKind::Cell(value_ty, inner) = target_kind {
                            let value_ty = *value_ty;
                            if *op == BinaryOp::Add && matches!(**inner, LocalKind::String) {
                                func.instruction(&Instruction::LocalGet(local_idx));
                                func.instruction(&Instruction::LocalGet(local_idx));
                                emit_mem_load(func, WasmType::I32);
                                let expr_kind = infer_expr_kind(
                                    expr,
                                    locals,
                                    functions,
                                    table_indices,
                                    anon_map,
                                );
                                let expr_ty = compile_expr(
                                    expr,
                                    func,
                                    locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                match expr_kind {
                                    LocalKind::String => {
                                        coerce_type(func, expr_ty, WasmType::I32);
                                    }
                                    LocalKind::Int => {
                                        coerce_type(func, expr_ty, WasmType::I64);
                                        let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                                        func.instruction(&Instruction::Call(int_to_str_idx));
                                    }
                                    LocalKind::Bool => {
                                        coerce_type(func, expr_ty, WasmType::I32);
                                        let (bool_to_str_idx, _, _) =
                                            functions["__aipo_bool_to_str"];
                                        func.instruction(&Instruction::Call(bool_to_str_idx));
                                    }
                                    _ => {
                                        if expr_ty == WasmType::I64 {
                                            let (int_to_str_idx, _, _) =
                                                functions["__aipo_int_to_str"];
                                            func.instruction(&Instruction::Call(int_to_str_idx));
                                        } else {
                                            coerce_type(func, expr_ty, WasmType::I32);
                                        }
                                    }
                                }
                                let (str_concat_idx, _, _) = functions["__aipo_str_concat"];
                                func.instruction(&Instruction::Call(str_concat_idx));
                                emit_mem_store(func, WasmType::I32, 2);
                            } else {
                                func.instruction(&Instruction::LocalGet(local_idx));
                                func.instruction(&Instruction::LocalGet(local_idx));
                                emit_mem_load(func, value_ty);
                                let expr_ty = compile_expr(
                                    expr,
                                    func,
                                    locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                emit_binary_op(func, *op, value_ty, expr_ty, *span)?;
                                emit_mem_store(func, value_ty, 3);
                            }
                            // `target_ty` is the cell pointer; the value type came from
                            // the kind.
                            let _ = target_ty;
                            emit_stmt_failure_check(
                                func,
                                control_stack,
                                async_helpers.fail_globals,
                                return_type,
                                stmt,
                            );
                            continue;
                        }
                        if *op == BinaryOp::Add && matches!(target_kind, LocalKind::String) {
                            func.instruction(&Instruction::LocalGet(local_idx));
                            let expr_kind =
                                infer_expr_kind(expr, locals, functions, table_indices, anon_map);
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            match expr_kind {
                                LocalKind::String => {
                                    coerce_type(func, expr_ty, WasmType::I32);
                                }
                                LocalKind::Int => {
                                    coerce_type(func, expr_ty, WasmType::I64);
                                    let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                                    func.instruction(&Instruction::Call(int_to_str_idx));
                                }
                                LocalKind::Bool => {
                                    coerce_type(func, expr_ty, WasmType::I32);
                                    let (bool_to_str_idx, _, _) = functions["__aipo_bool_to_str"];
                                    func.instruction(&Instruction::Call(bool_to_str_idx));
                                }
                                _ => {
                                    if expr_ty == WasmType::I64 {
                                        let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                                        func.instruction(&Instruction::Call(int_to_str_idx));
                                    } else {
                                        coerce_type(func, expr_ty, WasmType::I32);
                                    }
                                }
                            }
                            let (str_concat_idx, _, _) = functions["__aipo_str_concat"];
                            func.instruction(&Instruction::Call(str_concat_idx));
                            func.instruction(&Instruction::LocalSet(local_idx));
                        } else {
                            func.instruction(&Instruction::LocalGet(local_idx));
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            emit_binary_op(func, *op, target_ty, expr_ty, *span)?;
                            func.instruction(&Instruction::LocalSet(local_idx));
                        }
                    } else if let Some(&(global_idx, global_ty, ref global_kind)) =
                        functions.module_globals.get(name)
                    {
                        // A module binding compounds into its global, which is the one
                        // cell every function that names it shares.
                        if *op == BinaryOp::Add && matches!(global_kind, LocalKind::String) {
                            func.instruction(&Instruction::GlobalGet(global_idx));
                            let expr_kind =
                                infer_expr_kind(expr, locals, functions, table_indices, anon_map);
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            match expr_kind {
                                LocalKind::String => {
                                    coerce_type(func, expr_ty, WasmType::I32);
                                }
                                LocalKind::Int => {
                                    coerce_type(func, expr_ty, WasmType::I64);
                                    let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                                    func.instruction(&Instruction::Call(int_to_str_idx));
                                }
                                LocalKind::Bool => {
                                    coerce_type(func, expr_ty, WasmType::I32);
                                    let (bool_to_str_idx, _, _) = functions["__aipo_bool_to_str"];
                                    func.instruction(&Instruction::Call(bool_to_str_idx));
                                }
                                _ => {
                                    if expr_ty == WasmType::I64 {
                                        let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                                        func.instruction(&Instruction::Call(int_to_str_idx));
                                    } else {
                                        coerce_type(func, expr_ty, WasmType::I32);
                                    }
                                }
                            }
                            let (str_concat_idx, _, _) = functions["__aipo_str_concat"];
                            func.instruction(&Instruction::Call(str_concat_idx));
                            func.instruction(&Instruction::GlobalSet(global_idx));
                        } else {
                            func.instruction(&Instruction::GlobalGet(global_idx));
                            let expr_ty = compile_expr(
                                expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            emit_binary_op(func, *op, global_ty, expr_ty, *span)?;
                            func.instruction(&Instruction::GlobalSet(global_idx));
                        }
                    } else {
                        // Approximation: unknown/captured assignment target is a no-op.
                        let _ = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        );
                        func.instruction(&Instruction::Drop);
                    }
                }
                HirExpr::Dot(receiver, field_name, _) => {
                    let receiver_struct_name = match &**receiver {
                        HirExpr::Identifier(name, _) => {
                            locals.get(name).and_then(|(_, _, kind)| match kind {
                                LocalKind::Struct(s_name) => Some(s_name.as_str()),
                                _ => None,
                            })
                        }
                        _ => None,
                    };
                    let field_info = if let Some(s_name) = receiver_struct_name {
                        structs
                            .get(s_name)
                            .and_then(|s| s.fields.get(field_name).copied())
                    } else {
                        structs
                            .values()
                            .find_map(|s| s.fields.get(field_name).copied())
                    };

                    if let Some((field_offset, field_ty)) = field_info {
                        let dot_temp = locals["__dot_temp"].0;
                        let r_ty = compile_expr(
                            receiver,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        func.instruction(&Instruction::LocalSet(dot_temp));

                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        match field_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 2,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I64 => {
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                        }

                        let expr_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_binary_op(func, *op, field_ty, expr_ty, *span)?;
                        match field_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 2,
                                    memory_index: 0,
                                }));
                            }
                            WasmType::I64 => {
                                func.instruction(&Instruction::I64Store(MemArg {
                                    offset: field_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                        }
                    } else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: format!("unknown field `{field_name}` on struct"),
                            span: *span,
                        });
                    }
                }
                HirExpr::Index(coll, index, index_span) => {
                    let coll_kind =
                        infer_expr_kind(coll, locals, functions, table_indices, anon_map);
                    let dot_temp = locals["__dot_temp"].0;
                    let c_ty = compile_expr(
                        coll,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, c_ty, WasmType::I32);
                    func.instruction(&Instruction::LocalSet(dot_temp));

                    if matches!(coll_kind, LocalKind::Dict(..)) {
                        let (dict_get_idx, _, _) = functions["__aipo_dict_get"];
                        let (dict_set_idx, _, _) = functions["__aipo_dict_set"];
                        let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                        // Distinct slots per consumer: the value expression and the
                        // key-pair helper each stage through the shared scratch pool, so
                        // reusing one slot for two live values lets the second clobber
                        // the first.
                        let key_temp = locals["__or_else_temp_0"].0;
                        let val_temp = locals["__or_else_temp_1"].0;

                        let _ = (string_hash_idx,);
                        // A Float value lives in the slot as its bit pattern, so the
                        // read and the write go through the ABI conversion instead of
                        // treating the slot as an Int.
                        let value_ty = match &coll_kind {
                            LocalKind::Dict(_, value) => kind_wasm_type(value),
                            _ => WasmType::I64,
                        };
                        // The key pair is `(hash, raw)`: the hash drives lookup, the raw
                        // value is stored beside it so `keys()` can hand it back.
                        let raw_temp = locals["__or_else_temp_2"].0;
                        compile_dict_key_pair(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        func.instruction(&Instruction::LocalSet(raw_temp));
                        func.instruction(&Instruction::LocalSet(key_temp));

                        // Load current value
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(key_temp));
                        func.instruction(&Instruction::Call(dict_get_idx));
                        emit_from_abi(func, value_ty);

                        // Compile expr and perform op
                        let expr_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_binary_op(func, *op, value_ty, expr_ty, *index_span)?;
                        emit_to_abi(func, value_ty);
                        func.instruction(&Instruction::LocalSet(val_temp));

                        // Store new value: the hash and the raw key both go back in.
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(key_temp));
                        func.instruction(&Instruction::LocalGet(raw_temp));
                        func.instruction(&Instruction::LocalGet(val_temp));
                        func.instruction(&Instruction::Call(dict_set_idx));
                        func.instruction(&Instruction::Drop);
                    } else if matches!(coll_kind, LocalKind::Bytes) {
                        let (bytes_get_idx, _, _) = functions["__aipo_bytes_get"];
                        let (bytes_set_idx, _, _) = functions["__aipo_bytes_set"];
                        let idx_temp = locals["__call_temp_0"].0;
                        let val_temp = locals["__or_else_temp_0"].0;

                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I32);
                        func.instruction(&Instruction::LocalSet(idx_temp));

                        // Load current byte
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::Call(bytes_get_idx));

                        // Compile expr and perform op
                        let expr_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_binary_op(func, *op, WasmType::I64, expr_ty, *index_span)?;
                        func.instruction(&Instruction::LocalSet(val_temp));

                        // Store new byte
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::LocalGet(val_temp));
                        func.instruction(&Instruction::Call(bytes_set_idx));
                        func.instruction(&Instruction::Drop);
                    } else {
                        // List
                        let (list_get_idx, _, _) = functions["__aipo_list_get"];
                        let (list_set_idx, _, _) = functions["__aipo_list_set"];
                        let idx_temp = locals["__call_temp_0"].0;
                        let val_temp = locals["__or_else_temp_0"].0;

                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I32);
                        func.instruction(&Instruction::LocalSet(idx_temp));

                        // Load current element
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::Call(list_get_idx));
                        // A Float element occupies the `i64` slot as its bit pattern.
                        let elem_ty = match &coll_kind {
                            LocalKind::List(inner) => kind_wasm_type(inner),
                            _ => WasmType::I64,
                        };
                        emit_from_abi(func, elem_ty);

                        // Compile expr and perform op
                        let expr_ty = compile_expr(
                            expr,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_binary_op(func, *op, elem_ty, expr_ty, *index_span)?;
                        emit_to_abi(func, elem_ty);
                        func.instruction(&Instruction::LocalSet(val_temp));

                        // Store new element
                        func.instruction(&Instruction::LocalGet(dot_temp));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::LocalGet(val_temp));
                        func.instruction(&Instruction::Call(list_set_idx));
                        func.instruction(&Instruction::Drop);
                    }
                }
                _ => {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: "unsupported compound assignment target in Wasm backend".into(),
                        span: *span,
                    });
                }
            },
            HirStmt::Return(maybe_expr, span) => {
                // A `return` is a stable boundary: the operation ends here, so a
                // guarded instance it mutated is verified before the value leaves.
                emit_boundary_checks(
                    func,
                    locals,
                    functions,
                    static_strings,
                    async_helpers,
                    !is_top_level && !async_helpers.suppress_boundary,
                );
                if let Some(expr) = maybe_expr {
                    let expr_ty = compile_expr(
                        expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    if let Some(expected_ret) = return_type {
                        coerce_type(func, expr_ty, expected_ret);
                    }
                    // A returned expression can itself fail (`return Int("no")`).
                    // Left unchecked, the function hands back an unset value and the
                    // enclosing `attempt` never runs its handler.
                    if expr_may_fail(expr) {
                        let value_ty = return_type.unwrap_or(expr_ty);
                        if let Some(&(staged, _, _)) =
                            locals.get(&format!("__or_else_temp_{}", call_depth.min(7)))
                        {
                            emit_to_abi(func, value_ty);
                            func.instruction(&Instruction::LocalSet(staged));
                            emit_failure_check(
                                func,
                                control_stack,
                                async_helpers.fail_globals,
                                return_type,
                            );
                            func.instruction(&Instruction::LocalGet(staged));
                            emit_from_abi(func, value_ty);
                        }
                    }
                } else if return_type.is_some() {
                    return Err(WasmCompileError::TypeMismatch {
                        expected: format!("{return_type:?}"),
                        found: "void".into(),
                        span: *span,
                    });
                }
                func.instruction(&Instruction::Return);
                terminated = true;
            }
            HirStmt::If(if_stmt) => {
                compile_if_stmt(
                    if_stmt,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::While(cond, loop_body, _) => {
                compile_while_stmt(
                    cond,
                    loop_body,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::Loop(loop_body, _) => {
                compile_loop_stmt(
                    loop_body,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::Repeat(count, maybe_index, loop_body, _) => {
                compile_repeat_stmt(
                    count,
                    maybe_index.as_deref(),
                    loop_body,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::Each(bindings, iterable, loop_body, _) => {
                compile_each_stmt(
                    bindings,
                    iterable,
                    loop_body,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::Match(match_stmt) => {
                compile_match_stmt(
                    match_stmt,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::Break(span) => {
                if let Some(pos) = control_stack
                    .iter()
                    .rev()
                    .position(|f| *f == ControlFrame::LoopBreak)
                {
                    func.instruction(&Instruction::Br(pos as u32));
                } else {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: "break outside of loop".into(),
                        span: *span,
                    });
                }
            }
            HirStmt::Continue(span) => {
                if let Some(pos) = control_stack.iter().rev().position(|f| {
                    *f == ControlFrame::RepeatStep || *f == ControlFrame::LoopContinue
                }) {
                    func.instruction(&Instruction::Br(pos as u32));
                } else {
                    return Err(WasmCompileError::UnsupportedStmt {
                        message: "continue outside of loop".into(),
                        span: *span,
                    });
                }
            }
            HirStmt::Expr(expr) => {
                let expr_ty = compile_expr(
                    expr,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                if is_top_level && is_last && return_type.is_some() {
                    if let Some(expected_ret) = return_type {
                        coerce_type(func, expr_ty, expected_ret);
                    }
                    terminated = true;
                } else {
                    func.instruction(&Instruction::Drop);
                }
            }
            HirStmt::AwaitDo(inner_stmts, _) => {
                let inner_term = compile_stmts(
                    inner_stmts,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    false,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
                if inner_term {
                    terminated = true;
                }
            }
            HirStmt::Fail(expr, _) => {
                let msg_ty = compile_expr(
                    expr,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, msg_ty, WasmType::I32);
                func.instruction(&Instruction::GlobalSet(
                    async_helpers.fail_globals.message_idx,
                ));
                func.instruction(&Instruction::I32Const(1));
                func.instruction(&Instruction::GlobalSet(
                    async_helpers.fail_globals.status_idx,
                ));

                // Inside an `attempt`, raising a failure unwinds to the handler
                // block instead of returning from the function.
                if let Some(depth) = control_stack
                    .iter()
                    .rev()
                    .position(|frame| *frame == ControlFrame::AttemptHandler)
                {
                    func.instruction(&Instruction::Br(depth as u32));
                } else {
                    match return_type {
                        Some(WasmType::I64) => {
                            func.instruction(&Instruction::I64Const(0));
                        }
                        Some(WasmType::I32) => {
                            func.instruction(&Instruction::I32Const(0));
                        }
                        Some(WasmType::F64) => {
                            func.instruction(&Instruction::F64Const(0.0.into()));
                        }
                        None => {}
                    }
                    func.instruction(&Instruction::Return);
                }
                terminated = true;
            }
            HirStmt::Attempt(attempt_stmt) => {
                compile_attempt_stmt(
                    attempt_stmt,
                    is_top_level,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    return_type,
                    repeat_id,
                    struct_depth,
                    call_depth,
                )?;
            }
            HirStmt::FnDecl(f) => {
                // A nested `fn` becomes the same record a `fn` expression does, with
                // its own name as environment slot 0 so the body can recurse.
                let Some(anon_name) = anon_map.get(&f.span).cloned() else {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!("nested `fn {}` has no registered body", f.name),
                        span: f.span,
                    });
                };
                let body_name = if f.is_async {
                    format!("__async_body_{anon_name}")
                } else {
                    anon_name.clone()
                };
                let table_idx = table_indices
                    .get(&anon_name)
                    .or_else(|| table_indices.get(&body_name))
                    .copied();
                let (Some(table_idx), Some(&(local_idx, _, _))) = (table_idx, locals.get(&f.name))
                else {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!("nested `fn {}` could not be bound", f.name),
                        span: f.span,
                    });
                };
                let captures = functions
                    .captures
                    .get(&body_name)
                    .cloned()
                    .unwrap_or_default();
                let mut cell_slots = Vec::with_capacity(captures.len());
                for (name, _, _) in &captures {
                    match locals.get(name) {
                        Some(&(slot, _, LocalKind::Cell(..))) => cell_slots.push(slot),
                        _ => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: format!(
                                    "nested `fn {}` captures `{name}`, which this frame does \
                                     not hold in a shared cell; use --engine=vm",
                                    f.name
                                ),
                                span: f.span,
                            });
                        }
                    }
                }
                let depth = call_depth.min(7);
                emit_closure_record(
                    func,
                    alloc_func_idx,
                    table_idx,
                    &cell_slots,
                    functions.self_binding.contains_key(&body_name),
                    locals[&format!("__env_new_{depth}")].0,
                    locals[&format!("__rec_new_{depth}")].0,
                    kind_tag(functions.return_kinds.get(&body_name)),
                );
                func.instruction(&Instruction::LocalSet(local_idx));
            }
        }

        // Statement-boundary failure propagation. Skipped once the path is
        // already terminated, since `Return`/`Break` leave no code to guard.
        if !terminated {
            emit_stmt_failure_check(
                func,
                control_stack,
                async_helpers.fail_globals,
                return_type,
                stmt,
            );
        }
    }

    Ok(terminated)
}

/// Compiles an `if ... elif ... else` statement block.
#[allow(clippy::too_many_arguments)]
fn compile_if_stmt(
    if_stmt: &HirIfStmt,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    let cond_ty = compile_expr(
        &if_stmt.condition,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    coerce_to_bool(func, cond_ty);

    control_stack.push(ControlFrame::Block);
    func.instruction(&Instruction::If(BlockType::Empty));
    compile_stmts(
        &if_stmt.then_branch,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;

    let has_elifs = !if_stmt.elif_branches.is_empty();
    let has_else = if_stmt.else_branch.is_some();

    if has_elifs || has_else {
        func.instruction(&Instruction::Else);

        let mut elif_count = 0;
        for (elif_cond, elif_body) in &if_stmt.elif_branches {
            let e_cond_ty = compile_expr(
                elif_cond,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_to_bool(func, e_cond_ty);

            control_stack.push(ControlFrame::Block);
            func.instruction(&Instruction::If(BlockType::Empty));
            compile_stmts(
                elif_body,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                return_type,
                false,
                repeat_id,
                struct_depth,
                call_depth,
            )?;
            func.instruction(&Instruction::Else);
            elif_count += 1;
        }

        if let Some(else_branch) = &if_stmt.else_branch {
            compile_stmts(
                else_branch,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                return_type,
                false,
                repeat_id,
                struct_depth,
                call_depth,
            )?;
        }

        for _ in 0..elif_count {
            control_stack.pop();
            func.instruction(&Instruction::End);
        }
    }

    control_stack.pop();
    func.instruction(&Instruction::End);
    Ok(())
}

/// Compiles a `while condition { body }` loop.
#[allow(clippy::too_many_arguments)]
fn compile_while_stmt(
    cond: &HirExpr,
    loop_body: &[HirStmt],
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    control_stack.push(ControlFrame::LoopBreak);
    func.instruction(&Instruction::Block(BlockType::Empty));

    control_stack.push(ControlFrame::LoopContinue);
    func.instruction(&Instruction::Loop(BlockType::Empty));

    let cond_ty = compile_expr(
        cond,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    coerce_to_bool(func, cond_ty);
    func.instruction(&Instruction::I32Eqz);

    let break_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopBreak)
        .unwrap() as u32;
    func.instruction(&Instruction::BrIf(break_depth));

    compile_stmts(
        loop_body,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;

    let loop_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopContinue)
        .unwrap() as u32;
    func.instruction(&Instruction::Br(loop_depth));

    control_stack.pop();
    func.instruction(&Instruction::End);
    control_stack.pop();
    func.instruction(&Instruction::End);

    Ok(())
}

/// Compiles an unconditional `loop { body }` structure.
#[allow(clippy::too_many_arguments)]
fn compile_loop_stmt(
    loop_body: &[HirStmt],
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    control_stack.push(ControlFrame::LoopBreak);
    func.instruction(&Instruction::Block(BlockType::Empty));

    control_stack.push(ControlFrame::LoopContinue);
    func.instruction(&Instruction::Loop(BlockType::Empty));

    compile_stmts(
        loop_body,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;

    let loop_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopContinue)
        .unwrap() as u32;
    func.instruction(&Instruction::Br(loop_depth));

    control_stack.pop();
    func.instruction(&Instruction::End);
    control_stack.pop();
    func.instruction(&Instruction::End);

    Ok(())
}

/// Compiles a counted `repeat count [as i] { body }` loop.
#[allow(clippy::too_many_arguments)]
fn compile_repeat_stmt(
    count: &HirExpr,
    maybe_index: Option<&str>,
    loop_body: &[HirStmt],
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    *repeat_id += 1;
    let id = *repeat_id;
    let limit_slot = locals[&format!("__repeat_limit_{id}")].0;
    let idx_slot = locals[&format!("__repeat_idx_{id}")].0;

    let count_ty = compile_expr(
        count,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    coerce_type(func, count_ty, WasmType::I64);
    func.instruction(&Instruction::LocalSet(limit_slot));

    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::LocalSet(idx_slot));

    control_stack.push(ControlFrame::LoopBreak);
    func.instruction(&Instruction::Block(BlockType::Empty));

    control_stack.push(ControlFrame::LoopContinue);
    func.instruction(&Instruction::Loop(BlockType::Empty));

    func.instruction(&Instruction::LocalGet(idx_slot));
    func.instruction(&Instruction::LocalGet(limit_slot));
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::I32Eqz);
    let break_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopBreak)
        .unwrap() as u32;
    func.instruction(&Instruction::BrIf(break_depth));

    if let Some(name) = maybe_index {
        let user_idx_slot = locals[name].0;
        func.instruction(&Instruction::LocalGet(idx_slot));
        func.instruction(&Instruction::LocalSet(user_idx_slot));
    }

    control_stack.push(ControlFrame::RepeatStep);
    func.instruction(&Instruction::Block(BlockType::Empty));
    compile_stmts(
        loop_body,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;
    control_stack.pop();
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::LocalGet(idx_slot));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::LocalSet(idx_slot));

    let loop_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopContinue)
        .unwrap() as u32;
    func.instruction(&Instruction::Br(loop_depth));

    control_stack.pop();
    func.instruction(&Instruction::End);
    control_stack.pop();
    func.instruction(&Instruction::End);

    Ok(())
}

/// Compiles an `each item in iterable` statement.
#[allow(clippy::too_many_arguments)]
fn compile_each_stmt(
    bindings: &[String],
    iterable: &HirExpr,
    loop_body: &[HirStmt],
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    *repeat_id += 1;
    let id = *repeat_id;
    let seq_slot = locals[&format!("__each_seq_{id}")].0;
    let cur_slot = locals[&format!("__each_cursor_{id}")].0;
    let len_slot = locals[&format!("__each_len_{id}")].0;

    let is_range = infer_expr_is_range(iterable, locals, functions, structs, table_indices);
    // A `Dict` iterates its entries in insertion order, not its storage slots: the
    // element count comes from the dict header and each entry yields its key and,
    // with two bindings, its value.
    // The pre-scan sees a `let` before the entry script promotes module bindings out
    // of its frame, so its kind may be unknown while the module table already holds
    // the refined one. Prefer a concrete kind over an unknown one.
    let iterable_kind = {
        let scanned = infer_expr_kind(iterable, locals, functions, table_indices, anon_map);
        if matches!(scanned, LocalKind::Unknown)
            && let HirExpr::Identifier(name, _) = iterable
            && let Some((_, _, kind)) = functions.module_globals.get(name)
        {
            kind.clone()
        } else {
            scanned
        }
    };
    let is_dict = matches!(iterable_kind, LocalKind::Dict(..));
    // A `String` iterates its code points, each a one-character String. Iterating it
    // as a List read the pool header as an element count, so the loop body never ran.
    let is_string = matches!(iterable_kind, LocalKind::String);

    let iter_ty = compile_expr(
        iterable,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    coerce_type(func, iter_ty, WasmType::I32);
    func.instruction(&Instruction::LocalSet(seq_slot));

    func.instruction(&Instruction::LocalGet(seq_slot));
    if is_range {
        let (range_len_idx, _, _) = functions["__aipo_range_len"];
        func.instruction(&Instruction::Call(range_len_idx));
    } else if is_dict {
        let (dict_len_idx, _, _) = functions["__aipo_dict_len"];
        func.instruction(&Instruction::Call(dict_len_idx));
    } else if is_string {
        let (str_len_idx, _, _) = functions["__aipo_str_len"];
        func.instruction(&Instruction::Call(str_len_idx));
    } else {
        let (list_len_idx, _, _) = functions["__aipo_list_len"];
        func.instruction(&Instruction::Call(list_len_idx));
    }
    func.instruction(&Instruction::LocalSet(len_slot));

    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::LocalSet(cur_slot));

    control_stack.push(ControlFrame::LoopBreak);
    func.instruction(&Instruction::Block(BlockType::Empty));

    control_stack.push(ControlFrame::LoopContinue);
    func.instruction(&Instruction::Loop(BlockType::Empty));

    func.instruction(&Instruction::LocalGet(cur_slot));
    func.instruction(&Instruction::LocalGet(len_slot));
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::I32Eqz);
    let break_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopBreak)
        .unwrap() as u32;
    func.instruction(&Instruction::BrIf(break_depth));

    // Canon binds one name to the natural element. With two names the first is the
    // key (a `Dict` key, or the positional index for a List/Range) and the second
    // is the value.
    if bindings.len() == 1 {
        let (slot, slot_ty, ref binding_kind) = locals[&bindings[0]];
        // A captured binding holds a cell pointer; the value's own representation is
        // what the branch below has to produce.
        let (value_ty, is_cell) = match binding_kind {
            LocalKind::Cell(value_ty, _) => (*value_ty, true),
            _ => (slot_ty, false),
        };
        if is_string {
            let (str_char_idx, _, _) = functions["__aipo_str_char"];
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(str_char_idx));
            // The binding slot may have been declared `i64` by pre-scan before the
            // iterable's kind was known.
            if value_ty != WasmType::I32 {
                func.instruction(&Instruction::I64ExtendI32U);
            }
        } else if is_dict {
            // One binding takes the key, matching canon's primary iteration.
            let (dict_key_idx, _, _) = functions["__aipo_dict_key_at"];
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(dict_key_idx));
            // The entry stores the raw key as `i64`; the slot's own type decides
            // whether it narrows. Pre-scan may have declared the slot `i64` when the
            // iterable's kind was not yet known.
            if value_ty == WasmType::I32 {
                func.instruction(&Instruction::I32WrapI64);
            }
        } else if is_range {
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I64Add);
        } else {
            let (list_get_idx, _, _) = functions["__aipo_list_get"];
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(list_get_idx));
        }
        if is_cell {
            store_new_cell(func, alloc_func_idx, slot, value_ty, locals, call_depth);
        } else {
            func.instruction(&Instruction::LocalSet(slot));
        }
    } else if bindings.len() >= 2 {
        let (key_slot, key_slot_ty, ref key_kind) = locals[&bindings[0]];
        let (value_slot, value_slot_ty, ref value_kind) = locals[&bindings[1]];
        let (key_ty, key_is_cell) = match key_kind {
            LocalKind::Cell(value_ty, _) => (*value_ty, true),
            _ => (key_slot_ty, false),
        };
        let (value_ty, value_is_cell) = match value_kind {
            LocalKind::Cell(value_ty, _) => (*value_ty, true),
            _ => (value_slot_ty, false),
        };
        if is_dict {
            let (dict_key_idx, _, _) = functions["__aipo_dict_key_at"];
            let (dict_value_idx, _, _) = functions["__aipo_dict_value_at"];
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(dict_key_idx));
            if key_ty == WasmType::I32 {
                func.instruction(&Instruction::I32WrapI64);
            }
            if key_is_cell {
                store_new_cell(func, alloc_func_idx, key_slot, key_ty, locals, call_depth);
            } else {
                func.instruction(&Instruction::LocalSet(key_slot));
            }
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(dict_value_idx));
            if value_ty == WasmType::I32 {
                func.instruction(&Instruction::I32WrapI64);
            }
            if value_is_cell {
                store_new_cell(
                    func,
                    alloc_func_idx,
                    value_slot,
                    value_ty,
                    locals,
                    call_depth,
                );
            } else {
                func.instruction(&Instruction::LocalSet(value_slot));
            }
            control_stack.push(ControlFrame::RepeatStep);
            func.instruction(&Instruction::Block(BlockType::Empty));
            compile_stmts(
                loop_body,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                return_type,
                false,
                repeat_id,
                struct_depth,
                call_depth,
            )?;
            control_stack.pop();
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::LocalSet(cur_slot));
            let loop_depth = control_stack
                .iter()
                .rev()
                .position(|f| *f == ControlFrame::LoopContinue)
                .unwrap() as u32;
            func.instruction(&Instruction::Br(loop_depth));
            control_stack.pop();
            func.instruction(&Instruction::End);
            control_stack.pop();
            func.instruction(&Instruction::End);
            return Ok(());
        }
        func.instruction(&Instruction::LocalGet(cur_slot));
        if key_is_cell {
            store_new_cell(func, alloc_func_idx, key_slot, key_ty, locals, call_depth);
        } else {
            func.instruction(&Instruction::LocalSet(key_slot));
        }

        if is_range {
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I64Add);
        } else {
            let (list_get_idx, _, _) = functions["__aipo_list_get"];
            func.instruction(&Instruction::LocalGet(seq_slot));
            func.instruction(&Instruction::LocalGet(cur_slot));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(list_get_idx));
        }
        if value_is_cell {
            store_new_cell(
                func,
                alloc_func_idx,
                value_slot,
                value_ty,
                locals,
                call_depth,
            );
        } else {
            func.instruction(&Instruction::LocalSet(value_slot));
        }
    }

    control_stack.push(ControlFrame::RepeatStep);
    func.instruction(&Instruction::Block(BlockType::Empty));
    compile_stmts(
        loop_body,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;
    control_stack.pop();
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::LocalGet(cur_slot));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::LocalSet(cur_slot));

    let loop_depth = control_stack
        .iter()
        .rev()
        .position(|f| *f == ControlFrame::LoopContinue)
        .unwrap() as u32;
    func.instruction(&Instruction::Br(loop_depth));

    control_stack.pop();
    func.instruction(&Instruction::End);
    control_stack.pop();
    func.instruction(&Instruction::End);

    Ok(())
}

/// Compiles a `match target when ... else ...` statement.
///
/// Each `when` arm lists one or more literal patterns compared by equality
/// against the target value; the first matching arm runs. Comparison uses the
/// type of the target as the reference, and literals are coerced to it.
#[allow(clippy::too_many_arguments)]
fn compile_match_stmt(
    match_stmt: &HirMatchStmt,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    *repeat_id += 1;
    let id = *repeat_id;
    let target_slot = locals[&format!("__match_target_{id}")].0;

    let target_ty = compile_expr(
        &match_stmt.target,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;

    // The target lives in an i64 scratch slot so it can be re-read once per arm.
    // A float keeps its IEEE-754 bits (`reinterpret`), not a truncation: an arm
    // such as `when 1.5` must not collapse onto `1`.
    if target_ty == WasmType::F64 {
        func.instruction(&Instruction::I64ReinterpretF64);
    } else {
        coerce_type(func, target_ty, WasmType::I64);
    }
    func.instruction(&Instruction::LocalSet(target_slot));

    // One block wraps the whole match so `br` skips the remaining arms.
    control_stack.push(ControlFrame::Block);
    func.instruction(&Instruction::Block(BlockType::Empty));

    for arm in &match_stmt.when_arms {
        // Each arm may list several patterns. Build a nested
        // `if a then 1 else (if b then 1 else ... 0)` chain so exactly one boolean
        // is left on the stack, then use it to guard the arm body.
        if arm.patterns.is_empty() {
            func.instruction(&Instruction::I32Const(0));
        } else {
            for pattern in &arm.patterns {
                match pattern {
                    aipo_hir::HirMatchPattern::Value(pattern) => {
                        compile_match_condition(
                            pattern,
                            target_slot,
                            target_ty,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                    }
                    aipo_hir::HirMatchPattern::Destructure(_) => {
                        func.instruction(&Instruction::LocalGet(target_slot));
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::I64Ne);
                    }
                    aipo_hir::HirMatchPattern::Variant {
                        enum_name,
                        variant_name,
                        ..
                    } => {
                        let full_name = match enum_name {
                            Some(e) => format!("{e}.{variant_name}"),
                            None => variant_name.clone(),
                        };
                        let expected_ptr = static_strings.get(&full_name).copied().unwrap_or(0);
                        func.instruction(&Instruction::LocalGet(target_slot));
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::I64Ne);

                        func.instruction(&Instruction::LocalGet(target_slot));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::I32Const(expected_ptr));
                        func.instruction(&Instruction::I32Eq);
                        func.instruction(&Instruction::I32And);
                    }
                }
                func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                func.instruction(&Instruction::I32Const(1));
                func.instruction(&Instruction::Else);
            }
            // All patterns failed.
            func.instruction(&Instruction::I32Const(0));
            // Close one `if` per pattern, innermost first.
            for _ in &arm.patterns {
                func.instruction(&Instruction::End);
            }
        }

        func.instruction(&Instruction::If(BlockType::Empty));
        for pattern in &arm.patterns {
            match pattern {
                aipo_hir::HirMatchPattern::Destructure(fields) => {
                    for f_name in fields {
                        let f_slot = locals[f_name].0;
                        let (f_offset, f_ty) = structs
                            .values()
                            .find_map(|s| s.fields.get(f_name).copied())
                            .unwrap_or((0, WasmType::I64));
                        func.instruction(&Instruction::LocalGet(target_slot));
                        func.instruction(&Instruction::I32WrapI64);
                        match f_ty {
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32Load(MemArg {
                                    offset: f_offset as u64,
                                    align: 2,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::I64ExtendI32U);
                            }
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64Load(MemArg {
                                    offset: f_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::I64ReinterpretF64);
                            }
                            _ => {
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset: f_offset as u64,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                        }
                        func.instruction(&Instruction::LocalSet(f_slot));
                    }
                }
                aipo_hir::HirMatchPattern::Variant {
                    enum_name,
                    variant_name,
                    payload,
                    ..
                } => {
                    let full_name = match enum_name {
                        Some(e) => format!("{e}.{variant_name}"),
                        None => variant_name.clone(),
                    };
                    match payload {
                        aipo_hir::HirVariantPatternPayload::Unit => {}
                        aipo_hir::HirVariantPatternPayload::Tuple(ids) => {
                            for (idx, id) in ids.iter().enumerate() {
                                let f_slot = locals[id].0;
                                let f_offset = (8 + idx * 8) as u64;
                                func.instruction(&Instruction::LocalGet(target_slot));
                                func.instruction(&Instruction::I32WrapI64);
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset: f_offset,
                                    align: 3,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::LocalSet(f_slot));
                            }
                        }
                        aipo_hir::HirVariantPatternPayload::Struct(ids) => {
                            for (idx, id) in ids.iter().enumerate() {
                                let f_slot = locals[id].0;
                                let f_offset = if let Some(layout) = structs.get(&full_name) {
                                    layout
                                        .fields
                                        .get(id)
                                        .map(|(off, _)| *off as u64)
                                        .unwrap_or((8 + idx * 8) as u64)
                                } else {
                                    (8 + idx * 8) as u64
                                };
                                func.instruction(&Instruction::LocalGet(target_slot));
                                func.instruction(&Instruction::I32WrapI64);
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset: f_offset,
                                    align: 3,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::LocalSet(f_slot));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(guard) = &arm.guard {
            let guard_ty = compile_expr(
                guard,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_to_bool(func, guard_ty);
            func.instruction(&Instruction::If(BlockType::Empty));
            let term = compile_stmts(
                &arm.body,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                return_type,
                false,
                repeat_id,
                struct_depth,
                call_depth,
            )?;
            if !term {
                func.instruction(&Instruction::Br(2));
            }
            func.instruction(&Instruction::End);
        } else {
            let term = compile_stmts(
                &arm.body,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                return_type,
                false,
                repeat_id,
                struct_depth,
                call_depth,
            )?;
            if !term {
                func.instruction(&Instruction::Br(1));
            }
        }
        func.instruction(&Instruction::End);
    }

    if let Some(else_body) = &match_stmt.else_arm {
        compile_stmts(
            else_body,
            func,
            locals,
            functions,
            control_stack,
            structs,
            static_strings,
            table_indices,
            anon_map,
            indirect_sigs,
            alloc_func_idx,
            async_helpers,
            return_type,
            false,
            repeat_id,
            struct_depth,
            call_depth,
        )?;
    }

    control_stack.pop();
    func.instruction(&Instruction::End);
    Ok(())
}

/// Compiles a single `when` pattern, leaving a boolean `i32` on the stack.
///
/// String patterns compare pointers, so they use a raw pointer equality check
/// against the static string pool entry the compiler already allocated.
#[allow(clippy::too_many_arguments)]
fn compile_match_condition(
    pattern: &HirExpr,
    target_slot: u32,
    _target_ty: WasmType,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    if let HirExpr::Literal(Literal::String(text, _), _) = pattern {
        let ptr = static_strings.get(text.as_str()).copied().ok_or(
            WasmCompileError::UnsupportedExpr {
                message: "string pattern is missing from the static pool".into(),
                span: pattern.span(),
            },
        )?;
        // The target is staged in an `i64` scratch slot, so the pointer has to be
        // narrowed before the comparison. Comparing an `i64` against an `i32`
        // constant produces a module the Wasm validator rejects outright.
        let (string_eq_idx, _, _) = functions["__aipo_str_eq"];
        func.instruction(&Instruction::LocalGet(target_slot));
        func.instruction(&Instruction::I32WrapI64);
        func.instruction(&Instruction::I32Const(ptr));
        // Pattern matching compares *values*, not addresses: two equal strings
        // built at runtime live at different offsets in linear memory.
        func.instruction(&Instruction::Call(string_eq_idx));
    } else {
        let pat_ty = compile_expr(
            pattern,
            func,
            locals,
            functions,
            control_stack,
            structs,
            static_strings,
            table_indices,
            anon_map,
            indirect_sigs,
            alloc_func_idx,
            async_helpers,
            struct_depth,
            call_depth,
        )?;
        // Both sides are staged as `i64` bits, so a float pattern compares its
        // reinterpeted bits instead of truncating to an integer.
        if pat_ty == WasmType::F64 {
            func.instruction(&Instruction::I64ReinterpretF64);
        } else {
            coerce_type(func, pat_ty, WasmType::I64);
        }
        func.instruction(&Instruction::LocalGet(target_slot));
        func.instruction(&Instruction::I64Eq);
    }
    Ok(())
}

/// Compiles `attempt { body } failed [err] { handler }`.
///
/// The body runs inside a block marked as the target for failure propagation, so
/// a statement-boundary failure check inside the body branches out instead of
/// returning from the function. Whether the body fell through or unwound is
/// then decided by the failure flag, which the handler clears before running.
#[allow(clippy::too_many_arguments)]
fn compile_attempt_stmt(
    attempt: &HirAttemptStmt,
    is_top_level: bool,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    return_type: Option<WasmType>,
    repeat_id: &mut u32,
    struct_depth: usize,
    call_depth: usize,
) -> Result<(), WasmCompileError> {
    let fg = async_helpers.fail_globals;

    control_stack.push(ControlFrame::AttemptHandler);
    func.instruction(&Instruction::Block(BlockType::Empty));

    compile_stmts(
        &attempt.body,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        // The guard block carries no result, so its body must not treat a trailing
        // expression as the function's return value. The boundary flag is inherited:
        // a field write inside an entry `attempt` is still a statement boundary.
        None,
        is_top_level,
        repeat_id,
        struct_depth,
        call_depth,
    )?;

    control_stack.pop();
    func.instruction(&Instruction::End);

    // A non-zero status means the body unwound here with a pending failure.
    func.instruction(&Instruction::GlobalGet(fg.status_idx));
    func.instruction(&Instruction::If(BlockType::Empty));

    // Clear the failure flag before the handler body runs, so the handler is
    // free to raise its own failure.
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::GlobalSet(fg.status_idx));
    // Recovery commits the writes made before the attempt, so the journal stops
    // here rather than restoring them at the enclosing boundary.
    for slot in [async_helpers.journal, async_helpers.journal2] {
        func.instruction(&Instruction::I32Const(0));
        func.instruction(&Instruction::GlobalSet(slot.live));
    }

    // Bind the error variable, if the source named one.
    if let Some(err_name) = &attempt.error_binding
        && let Some(&(slot, _, _)) = locals.get(err_name)
    {
        func.instruction(&Instruction::GlobalGet(fg.message_idx));
        func.instruction(&Instruction::LocalSet(slot));
    }

    compile_stmts(
        &attempt.handler,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        return_type,
        false,
        repeat_id,
        struct_depth,
        call_depth,
    )?;

    func.instruction(&Instruction::End);
    Ok(())
}

/// Leaves the position of an indexed read on the stack, counting a negative one
/// from the end, as canon does.
///
/// Both the container and the position are staged: the length call needs the
/// container back after the index expression has already run.
fn emit_positional_index(func: &mut Function, container_slot: u32, index_slot: u32, len_idx: u32) {
    func.instruction(&Instruction::LocalGet(index_slot));
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    func.instruction(&Instruction::LocalGet(index_slot));
    func.instruction(&Instruction::LocalGet(container_slot));
    func.instruction(&Instruction::Call(len_idx));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Else);
    func.instruction(&Instruction::LocalGet(index_slot));
    func.instruction(&Instruction::End);
}

/// Emits a load of a cell's contents: the address is already on the stack.
fn emit_mem_load(func: &mut Function, ty: WasmType) {
    let _ = match ty {
        WasmType::I32 => func.instruction(&Instruction::I32Load(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        })),
        WasmType::I64 => func.instruction(&Instruction::I64Load(MemArg {
            offset: 0,
            align: 3,
            memory_index: 0,
        })),
        WasmType::F64 => func.instruction(&Instruction::F64Load(MemArg {
            offset: 0,
            align: 3,
            memory_index: 0,
        })),
    };
}

/// Emits a store of a cell's contents: the address is pushed below the value.
fn emit_mem_store(func: &mut Function, ty: WasmType, _align: u32) {
    // Alignment is a promise to the engine, not a hint: a natural alignment larger
    // than the type allows is invalid, so it comes from the type.
    let align = match ty {
        WasmType::I32 => 2,
        WasmType::I64 | WasmType::F64 => 3,
    };
    let _ = match ty {
        WasmType::I32 => func.instruction(&Instruction::I32Store(MemArg {
            offset: 0,
            align,
            memory_index: 0,
        })),
        WasmType::I64 => func.instruction(&Instruction::I64Store(MemArg {
            offset: 0,
            align,
            memory_index: 0,
        })),
        WasmType::F64 => func.instruction(&Instruction::F64Store(MemArg {
            offset: 0,
            align,
            memory_index: 0,
        })),
    };
}

/// Allocates a fresh cell, stores the value on the stack into it, and points the
/// binding's slot at it.
///
/// A fresh cell per store is deliberate: a loop that builds one closure per
/// iteration gives each closure its own box, so three closures keep three values.
fn store_new_cell(
    func: &mut Function,
    alloc_func_idx: u32,
    slot: u32,
    value_ty: WasmType,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    call_depth: usize,
) {
    let depth = call_depth.min(7);
    let suffix = match value_ty {
        WasmType::I32 => "i32",
        WasmType::I64 => "i64",
        WasmType::F64 => "f64",
    };
    let value_slot = locals[&format!("__cell_val_{suffix}_{depth}")].0;
    let cell_slot = locals[&format!("__env_new_{depth}")].0;
    func.instruction(&Instruction::LocalSet(value_slot));
    func.instruction(&Instruction::I32Const(8));
    func.instruction(&Instruction::Call(alloc_func_idx));
    func.instruction(&Instruction::LocalSet(cell_slot));
    func.instruction(&Instruction::LocalGet(cell_slot));
    func.instruction(&Instruction::LocalGet(value_slot));
    emit_mem_store(func, value_ty, 3);
    func.instruction(&Instruction::LocalGet(cell_slot));
    func.instruction(&Instruction::LocalSet(slot));
}

/// Numeric tag a closure record carries for its result's kind.
///
/// A call through a dict value or a parameter cannot know the callee's return
/// kind, so the record answers for it and the print path dispatches at runtime.
/// The `kind_tag` a collection comparison can use, when the compiler proved one.
///
/// Untagged collection elements are raw handles, so a kind this returns `None`
/// for (List, Dict, Struct, Unknown) has no sound comparison; the dispatch
/// refuses instead of comparing handles.
fn comparable_kind_tag(kind: &LocalKind) -> Option<i32> {
    match kind {
        LocalKind::Int | LocalKind::Bool | LocalKind::Float | LocalKind::String => {
            Some(kind_tag(Some(kind)))
        }
        LocalKind::Cell(_, inner) => comparable_kind_tag(inner),
        _ => None,
    }
}

fn kind_tag(kind: Option<&LocalKind>) -> i32 {
    match kind {
        Some(LocalKind::Bool) => 1,
        Some(LocalKind::Float) => 2,
        Some(LocalKind::String) => 3,
        Some(LocalKind::List(_)) => 4,
        Some(LocalKind::Dict(..)) => 5,
        Some(LocalKind::Struct(_)) => 6,
        _ => 0,
    }
}

/// Builds a closure record `{table_idx @0, env @4, ret_kind @8}` and leaves it on the stack.
///
/// The environment is an array of cell addresses. A nested `fn` reserves slot 0
/// for its own record, so recursion inside the body finds the same record the
/// creation site stored.
#[allow(clippy::too_many_arguments)]
fn emit_closure_record(
    func: &mut Function,
    alloc_func_idx: u32,
    table_idx: u32,
    cell_slots: &[u32],
    self_binding: bool,
    env_new_slot: u32,
    rec_new_slot: u32,
    ret_kind: i32,
) {
    let offset = usize::from(self_binding);
    let count = (cell_slots.len() + offset).max(1);
    func.instruction(&Instruction::I32Const((count * 4) as i32));
    func.instruction(&Instruction::Call(alloc_func_idx));
    func.instruction(&Instruction::LocalSet(env_new_slot));
    for (i, slot) in cell_slots.iter().enumerate() {
        func.instruction(&Instruction::LocalGet(env_new_slot));
        func.instruction(&Instruction::LocalGet(*slot));
        func.instruction(&Instruction::I32Store(MemArg {
            offset: ((i + offset) * 4) as u64,
            align: 2,
            memory_index: 0,
        }));
    }
    func.instruction(&Instruction::I32Const(12));
    func.instruction(&Instruction::Call(alloc_func_idx));
    func.instruction(&Instruction::LocalSet(rec_new_slot));
    func.instruction(&Instruction::LocalGet(rec_new_slot));
    func.instruction(&Instruction::I32Const(table_idx as i32));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::LocalGet(rec_new_slot));
    func.instruction(&Instruction::LocalGet(env_new_slot));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::LocalGet(rec_new_slot));
    func.instruction(&Instruction::I32Const(ret_kind));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 8,
        align: 2,
        memory_index: 0,
    }));
    if self_binding {
        func.instruction(&Instruction::LocalGet(env_new_slot));
        func.instruction(&Instruction::LocalGet(rec_new_slot));
        func.instruction(&Instruction::I32Store(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        }));
    }
    func.instruction(&Instruction::LocalGet(rec_new_slot));
}

/// Compresses a slice of local types into run-length encoded `(count, ValType)` pairs.
fn compress_locals(types: &[WasmType]) -> Vec<(u32, ValType)> {
    let mut compressed = Vec::new();
    for &ty in types {
        let val_ty: ValType = ty.into();
        if let Some((count, last_ty)) = compressed.last_mut()
            && *last_ty == val_ty
        {
            *count += 1;
            continue;
        }
        compressed.push((1, val_ty));
    }
    compressed
}

#[allow(clippy::too_many_arguments)]
/// Whether a call's callee is a value whose signature this frame cannot see.
///
/// `Case 2` of the call path falls back to the uniform ABI for exactly these
/// callees, so the result's real kind is only in the closure record: a function
/// held in a dict, a list, or reached through a parameter.
fn indirect_result_is_dynamic(
    callee: &HirExpr,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
) -> bool {
    match callee {
        // A literal `fn` at the call site is compiled directly, so its signature
        // is known.
        HirExpr::Fn(_) => false,
        HirExpr::Identifier(name, _) => {
            let local_fn = matches!(locals.get(name), Some((_, _, LocalKind::Fn(_))));
            let global_fn = matches!(
                functions.module_globals.get(name),
                Some((_, _, LocalKind::Fn(_)))
            );
            !local_fn
                && !global_fn
                && !functions.contains_key(name)
                && !functions.builtin_is_unshadowed(name)
        }
        // A call on a dot is a method, a builtin or a property, and the call path
        // dispatches those itself. Treating one as a bare value would read a tag
        // that no record wrote.
        HirExpr::Dot(..) => false,
        _ => true,
    }
}

/// Emits `join` over a list of task handles, leaving a new list of the values the
/// tasks produced, in list order.
///
/// `task.all` and a group's `wait` share this: both await every member, and the
/// order is the one the members were given.
fn emit_task_join_list(
    func: &mut Function,
    tasks_slot: u32,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    await_idx: u32,
    call_depth: usize,
) {
    let (list_new_idx, _, _) = functions["__aipo_list_new"];
    let (list_len_idx, _, _) = functions["__aipo_list_len"];
    let (list_get_idx, _, _) = functions["__aipo_list_get"];
    let (list_add_idx, _, _) = functions["__aipo_list_add"];
    let idx_slot = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
    let len_slot = locals[&format!("__i64_temp_{}", (call_depth + 1).min(7))].0;
    let out_slot = locals["__join_result"].0;
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::Call(list_new_idx));
    func.instruction(&Instruction::LocalSet(out_slot));
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::LocalSet(idx_slot));
    func.instruction(&Instruction::LocalGet(tasks_slot));
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::LocalSet(len_slot));
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    func.instruction(&Instruction::LocalGet(idx_slot));
    func.instruction(&Instruction::LocalGet(len_slot));
    func.instruction(&Instruction::I64GeS);
    func.instruction(&Instruction::BrIf(1));
    func.instruction(&Instruction::LocalGet(out_slot));
    func.instruction(&Instruction::LocalGet(tasks_slot));
    func.instruction(&Instruction::LocalGet(idx_slot));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_get_idx));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(await_idx));
    func.instruction(&Instruction::Call(list_add_idx));
    func.instruction(&Instruction::Drop);
    func.instruction(&Instruction::LocalGet(idx_slot));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::LocalSet(idx_slot));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::LocalGet(out_slot));
}

/// Emits `__aipo_task_create` for a `task.spawn(f, [a, b])` call, leaving the task
/// handle (`i32`) on the stack.
fn emit_spawn_task(
    func: &mut Function,
    args: &[HirCallArg],
    table_indices: &HashMap<String, u32>,
    create_idx: u32,
) {
    let table_idx = match args.first().map(|a| &a.value) {
        Some(HirExpr::Identifier(name, _)) => {
            // An async function's table entry is its body: the wrapper spawns, the
            // body runs inside the task.
            let body_name = format!("__async_body_{name}");
            table_indices
                .get(&body_name)
                .or_else(|| table_indices.get(name.as_str()))
                .copied()
        }
        _ => None,
    };
    let Some(table_idx) = table_idx else {
        // A dynamic target cannot be spawned by this backend.
        func.instruction(&Instruction::I32Const(0));
        return;
    };
    // The argument count and values come from the list literal in the second
    // position.
    let (mut arg_count, mut arg0, mut arg1) = (0i32, 0i64, 0i64);
    if let Some(HirExpr::List(items, _)) = args.get(1).map(|a| &a.value) {
        arg_count = i32::try_from(items.len().min(2)).unwrap_or(2);
        if let Some(HirExpr::Literal(Literal::Int(raw), _)) = items.first() {
            arg0 = raw.parse().unwrap_or(0);
        }
        if let Some(HirExpr::Literal(Literal::Int(raw), _)) = items.get(1) {
            arg1 = raw.parse().unwrap_or(0);
        }
    }
    func.instruction(&Instruction::I32Const(table_idx as i32));
    func.instruction(&Instruction::I32Const(arg_count));
    func.instruction(&Instruction::I64Const(arg0));
    func.instruction(&Instruction::I64Const(arg1));
    func.instruction(&Instruction::Call(create_idx));
}

#[allow(clippy::too_many_arguments)]
fn compile_print_arg(
    expr: &HirExpr,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    struct_depth: usize,
    call_depth: usize,
    io: HostIoHelpers,
) -> Result<(), WasmCompileError> {
    match expr {
        HirExpr::Call(callee, args, _)
            if matches!(&**callee, HirExpr::Identifier(name, _) if name == "String")
                && args.len() == 1 =>
        {
            compile_print_arg(
                &args[0].value,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
                io,
            )
        }
        // `d.get(k)` printed directly: the presence check is what makes `none`
        // distinguishable from a stored zero, which is why every other use of
        // `dict.get` is still refused.
        HirExpr::Call(callee, args, _)
            if args.len() == 1
                && matches!(
                    &**callee,
                    HirExpr::Dot(receiver, method, _)
                        if method == "get"
                            && matches!(
                                infer_expr_kind(
                                    receiver,
                                    locals,
                                    functions,
                                    table_indices,
                                    anon_map
                                ),
                                LocalKind::Dict(..)
                            )
                ) =>
        {
            let HirExpr::Dot(receiver, _, _) = &**callee else {
                unreachable!("guard checked the callee shape")
            };
            let value_kind =
                match infer_expr_kind(receiver, locals, functions, table_indices, anon_map) {
                    LocalKind::Dict(_, value) => *value,
                    _ => LocalKind::Unknown,
                };
            let depth = call_depth.min(7);
            let dict_slot = locals[&format!("__dict_temp_{depth}")].0;
            let key_slot = locals[&format!("__i64_temp_{depth}")].0;
            let (lookup_idx, _, _) = functions["__aipo_dict_lookup"];
            let (has_idx, _, _) = functions["__aipo_dict_has"];

            let r_ty = compile_expr(
                receiver,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_type(func, r_ty, WasmType::I32);
            func.instruction(&Instruction::LocalSet(dict_slot));

            let key_expr = &args[0].value;
            let key_kind = infer_expr_kind(key_expr, locals, functions, table_indices, anon_map);
            let k_ty = compile_expr(
                key_expr,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            if matches!(key_kind, LocalKind::String) {
                let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                coerce_type(func, k_ty, WasmType::I32);
                func.instruction(&Instruction::Call(string_hash_idx));
            } else {
                coerce_type(func, k_ty, WasmType::I64);
            }
            func.instruction(&Instruction::LocalSet(key_slot));

            func.instruction(&Instruction::LocalGet(dict_slot));
            func.instruction(&Instruction::LocalGet(key_slot));
            func.instruction(&Instruction::Call(has_idx));
            func.instruction(&Instruction::If(BlockType::Empty));
            func.instruction(&Instruction::LocalGet(dict_slot));
            func.instruction(&Instruction::LocalGet(key_slot));
            func.instruction(&Instruction::Call(lookup_idx));
            match &value_kind {
                LocalKind::String => {
                    func.instruction(&Instruction::I32WrapI64);
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::Bool => {
                    func.instruction(&Instruction::I32WrapI64);
                    func.instruction(&Instruction::Call(io.print_bool_idx));
                }
                LocalKind::Float => {
                    func.instruction(&Instruction::F64ReinterpretI64);
                    func.instruction(&Instruction::Call(io.print_float_idx));
                }
                LocalKind::Bytes => {
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("<bytes>").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::List(element) => {
                    func.instruction(&Instruction::I32WrapI64);
                    compile_print_list(
                        func,
                        WasmType::I32,
                        element,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                }
                LocalKind::Dict(_, value) => {
                    func.instruction(&Instruction::I32WrapI64);
                    compile_print_dict(
                        func,
                        WasmType::I32,
                        value,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                }
                _ => {
                    func.instruction(&Instruction::Call(io.print_int_idx));
                }
            }
            func.instruction(&Instruction::Else);
            func.instruction(&Instruction::I32Const(
                static_strings.get("none").copied().unwrap_or_default(),
            ));
            func.instruction(&Instruction::Call(io.print_str_idx));
            func.instruction(&Instruction::End);
            Ok(())
        }
        HirExpr::Call(callee, _, _) if indirect_result_is_dynamic(callee, locals, functions) => {
            let actual_ty = compile_expr(
                expr,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            // A closure's result kind is not knowable here, so the record's tag
            // decides how to render it. Everything is staged as `i64` because the
            // uniform ABI already carries the result that way.
            let staged = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
            let tag = locals[&format!("__dyn_kind_{}", call_depth.min(7))].0;
            emit_to_abi(func, actual_ty);
            func.instruction(&Instruction::LocalSet(staged));
            if expr_may_fail(expr) {
                emit_failure_check(
                    func,
                    control_stack,
                    async_helpers.fail_globals,
                    async_helpers.function_return,
                );
            }
            // Tag 3 is `String`, 2 `Float`, 1 `Bool`, and 0 anything numeric.
            // shortcut: a List/Dict/Struct result from a dynamically-reached
            // closure still renders as a number; reach it only through a statically
            // known function until the container rendering takes a runtime element
            // kind.
            for (tag_value, is_last) in [(3, false), (2, false), (1, false)] {
                func.instruction(&Instruction::LocalGet(tag));
                func.instruction(&Instruction::I32Const(tag_value));
                func.instruction(&Instruction::I32Eq);
                func.instruction(&Instruction::If(BlockType::Empty));
                func.instruction(&Instruction::LocalGet(staged));
                match tag_value {
                    3 | 1 => {
                        func.instruction(&Instruction::I32WrapI64);
                    }
                    _ => {
                        func.instruction(&Instruction::F64ReinterpretI64);
                    }
                }
                match tag_value {
                    3 => func.instruction(&Instruction::Call(io.print_str_idx)),
                    2 => func.instruction(&Instruction::Call(io.print_float_idx)),
                    _ => func.instruction(&Instruction::Call(io.print_bool_idx)),
                };
                let _ = is_last;
                func.instruction(&Instruction::Else);
            }
            func.instruction(&Instruction::LocalGet(staged));
            func.instruction(&Instruction::Call(io.print_int_idx));
            for _ in 0..3 {
                func.instruction(&Instruction::End);
            }
            Ok(())
        }
        _ => {
            let actual_ty = compile_expr(
                expr,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            let kind = infer_expr_kind(expr, locals, functions, table_indices, anon_map);
            // A call inside the argument may have raised a failure. Check it
            // before the value is rendered, so a statement such as
            // `io.println(f(may_fail()))` unwinds instead of printing a zero.
            if expr_may_fail(expr) {
                let staged = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                match actual_ty {
                    WasmType::F64 => {
                        func.instruction(&Instruction::I64ReinterpretF64);
                        func.instruction(&Instruction::LocalSet(staged));
                        emit_failure_check(
                            func,
                            control_stack,
                            async_helpers.fail_globals,
                            async_helpers.function_return,
                        );
                        func.instruction(&Instruction::LocalGet(staged));
                        func.instruction(&Instruction::F64ReinterpretI64);
                    }
                    WasmType::I32 => {
                        func.instruction(&Instruction::I64ExtendI32U);
                        func.instruction(&Instruction::LocalSet(staged));
                        emit_failure_check(
                            func,
                            control_stack,
                            async_helpers.fail_globals,
                            async_helpers.function_return,
                        );
                        func.instruction(&Instruction::LocalGet(staged));
                        func.instruction(&Instruction::I32WrapI64);
                    }
                    _ => {
                        func.instruction(&Instruction::LocalSet(staged));
                        emit_failure_check(
                            func,
                            control_stack,
                            async_helpers.fail_globals,
                            async_helpers.function_return,
                        );
                        func.instruction(&Instruction::LocalGet(staged));
                    }
                }
            }
            match kind {
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::Int) => {
                    // An optional Int renders the word `none` for the zero sentinel and
                    // the number otherwise, which is what `string.find` needs.
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                    func.instruction(&Instruction::I64Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::Call(io.print_int_idx));
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::Float) => {
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64ReinterpretF64);
                    func.instruction(&Instruction::I64Const(crate::runtime::FLOAT_NONE_BITS));
                    func.instruction(&Instruction::I64Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::Call(io.print_float_idx));
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::Bool) => {
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I32Const(2));
                    func.instruction(&Instruction::I32Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::Call(io.print_bool_idx));
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::String) => {
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I32Eqz);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::Bytes) => {
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let bytes_ptr = static_strings.get("<bytes>").copied().unwrap_or_default();
                    let staged = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I32Eqz);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::I32Const(bytes_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::List(_)) => {
                    let LocalKind::List(element) = inner.as_ref() else {
                        unreachable!("guard checked the inner kind")
                    };
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::I64ExtendI32U);
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64Const(0));
                    func.instruction(&Instruction::I64Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    compile_print_list(
                        func,
                        WasmType::I64,
                        element,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                    func.instruction(&Instruction::End);
                }
                LocalKind::Nullable(inner) if matches!(inner.as_ref(), LocalKind::Dict(..)) => {
                    let LocalKind::Dict(_, value) = inner.as_ref() else {
                        unreachable!("guard checked the inner kind")
                    };
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    let staged = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::I64ExtendI32U);
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64Const(0));
                    func.instruction(&Instruction::I64Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(staged));
                    compile_print_dict(
                        func,
                        WasmType::I64,
                        value,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                    func.instruction(&Instruction::End);
                }
                LocalKind::None => {
                    // `none` renders as the literal word, not as the sentinel the
                    // backend uses internally.
                    let none_ptr = static_strings.get("none").copied().unwrap_or_default();
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::I32Const(none_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::Json => {
                    let (idx, _, _) = functions["__aipo_json_display"];
                    func.instruction(&Instruction::Call(idx));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::Struct(name) if name == "Rng" => {
                    // Canon renders the generator as `Rng{seed: …, step: …}`;
                    // the handle is the backing dict, so both fields read back
                    // through the dict helpers.
                    let staged = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(staged));
                    let (hash_idx, _, _) = functions["__aipo_string_hash"];
                    let (lookup_idx, _, _) = functions["__aipo_dict_lookup"];
                    func.instruction(&Instruction::I32Const(
                        static_strings
                            .get(crate::random::RNG_PRINT_PREFIX)
                            .copied()
                            .unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("seed").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(hash_idx));
                    func.instruction(&Instruction::Call(lookup_idx));
                    func.instruction(&Instruction::Call(io.print_int_idx));
                    func.instruction(&Instruction::I32Const(
                        static_strings
                            .get(crate::random::RNG_PRINT_MID)
                            .copied()
                            .unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("step").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(hash_idx));
                    func.instruction(&Instruction::Call(lookup_idx));
                    func.instruction(&Instruction::Call(io.print_int_idx));
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("}").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::Bytes => {
                    // Canon renders a `Bytes` value as the literal `<bytes>`. Printing
                    // its payload would emit raw bytes, which are usually not text.
                    let bytes_ptr = static_strings.get("<bytes>").copied().unwrap_or_default();
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::I32Const(bytes_ptr));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::List(element) => {
                    compile_print_list(
                        func,
                        actual_ty,
                        &element,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                }
                LocalKind::Dict(_, value) => {
                    compile_print_dict(
                        func,
                        actual_ty,
                        &value,
                        locals,
                        static_strings,
                        functions,
                        async_helpers,
                        call_depth,
                        io,
                    )?;
                }
                LocalKind::String => {
                    coerce_type(func, actual_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(io.print_str_idx));
                }
                LocalKind::Bool => {
                    coerce_type(func, actual_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(io.print_bool_idx));
                }
                LocalKind::Range => {
                    // A `Range` is a handle, not a string: printing it through the
                    // string path emitted the header length as text. Canon renders
                    // it as `start..end`, so the two bounds are read back and the
                    // dots are printed between them.
                    let staged = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                    coerce_type(func, actual_ty, WasmType::I32);
                    func.instruction(&Instruction::LocalSet(staged));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64Load(MemArg {
                        offset: 0,
                        align: 3,
                        memory_index: 0,
                    }));
                    func.instruction(&Instruction::Call(io.print_int_idx));
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("..").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    func.instruction(&Instruction::LocalGet(staged));
                    func.instruction(&Instruction::I64Load(MemArg {
                        offset: 8,
                        align: 3,
                        memory_index: 0,
                    }));
                    func.instruction(&Instruction::Call(io.print_int_idx));
                }
                _ => match actual_ty {
                    WasmType::F64 => {
                        func.instruction(&Instruction::Call(io.print_float_idx));
                    }
                    WasmType::I32 => {
                        func.instruction(&Instruction::Call(io.print_str_idx));
                    }
                    _ => {
                        func.instruction(&Instruction::Call(io.print_int_idx));
                    }
                },
            }
            Ok(())
        }
    }
}

/// Emits the rendering of a `List` value on top of the stack.
///
/// Canon renders a list as `[a, b, c]`. The handle is already on the stack; this
/// walks it, printing each element through the same kind-directed dispatch the
/// scalar path uses, separated by `, `.
#[allow(clippy::too_many_arguments)]
fn compile_print_list(
    func: &mut Function,
    value_ty: WasmType,
    element: &LocalKind,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    static_strings: &HashMap<String, i32>,
    functions: &FunctionTable,
    async_helpers: AsyncHelpers,
    call_depth: usize,
    io: HostIoHelpers,
) -> Result<(), WasmCompileError> {
    let (list_len_idx, _, _) = functions["__aipo_list_len"];
    let (list_get_idx, _, _) = functions["__aipo_list_get"];

    // The handle is already on the stack; stage it and iterate.
    let handle = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
    let cursor = locals[&format!("__i64_temp_{}", (call_depth + 1).min(7))].0;
    let len_slot = locals[&format!("__i64_temp_{}", (call_depth + 2).min(7))].0;

    // Architecture: the handle travels as a pointer, but the staging locals are
    // shared with `_i64` scratch, so widen before storing.
    coerce_type(func, value_ty, WasmType::I32);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::LocalSet(handle));

    func.instruction(&Instruction::LocalGet(handle));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::LocalSet(len_slot));

    let open = static_strings.get("[").copied().unwrap_or_default();
    let close = static_strings.get("]").copied().unwrap_or_default();
    let sep = static_strings.get(", ").copied().unwrap_or_default();

    func.instruction(&Instruction::I32Const(open));
    func.instruction(&Instruction::Call(io.print_str_idx));

    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::LocalSet(cursor));

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::LocalGet(len_slot));
    func.instruction(&Instruction::I64GeS);
    func.instruction(&Instruction::BrIf(1));

    // A separator precedes every element but the first.
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::I32Const(sep));
    func.instruction(&Instruction::Call(io.print_str_idx));
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::LocalGet(handle));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_get_idx));

    // Elements are untyped in the handle, but the list's element kind says how to
    // render them: a list of strings must print text, not the pointer it stores.
    match element {
        LocalKind::String => {
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(io.print_str_idx));
        }
        LocalKind::Bool => {
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(io.print_bool_idx));
        }
        LocalKind::Float => {
            func.instruction(&Instruction::F64ReinterpretI64);
            func.instruction(&Instruction::Call(io.print_float_idx));
        }
        _ => {
            func.instruction(&Instruction::Call(io.print_int_idx));
        }
    }

    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::LocalSet(cursor));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::I32Const(close));
    func.instruction(&Instruction::Call(io.print_str_idx));
    let _ = async_helpers;
    Ok(())
}

/// Emits the rendering of a `Dict` value on top of the stack.
///
/// The VM renders a dict as `#{k1: v1, k2: v2}` in insertion order, so the
/// Wasm output carries the `#` too; without it a dict and a struct printed the
/// same way and the two backends disagreed on `String(dict)`.
#[allow(clippy::too_many_arguments)]
fn compile_print_dict(
    func: &mut Function,
    value_ty: WasmType,
    value_kind: &LocalKind,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    static_strings: &HashMap<String, i32>,
    functions: &FunctionTable,
    async_helpers: AsyncHelpers,
    call_depth: usize,
    io: HostIoHelpers,
) -> Result<(), WasmCompileError> {
    let (dict_len_idx, _, _) = functions["__aipo_dict_len"];
    let (dict_key_idx, _, _) = functions["__aipo_dict_key_at"];
    let (dict_value_idx, _, _) = functions["__aipo_dict_value_at"];

    let handle = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
    let len_slot = locals[&format!("__i64_temp_{}", (call_depth + 1).min(7))].0;
    let cursor = locals[&format!("__i64_temp_{}", (call_depth + 2).min(7))].0;

    // The handle travels as a pointer, but the staging locals are shared with the
    // `i64` scratch pool, so widen before storing.
    coerce_type(func, value_ty, WasmType::I32);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::LocalSet(handle));
    func.instruction(&Instruction::LocalGet(handle));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(dict_len_idx));
    func.instruction(&Instruction::LocalSet(len_slot));

    let open = static_strings.get("#{").copied().unwrap_or_default();
    let close = static_strings.get("}").copied().unwrap_or_default();
    let sep = static_strings.get(", ").copied().unwrap_or_default();
    let colon = static_strings.get(": ").copied().unwrap_or_default();

    func.instruction(&Instruction::I32Const(open));
    func.instruction(&Instruction::Call(io.print_str_idx));

    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::LocalSet(cursor));
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::LocalGet(len_slot));
    func.instruction(&Instruction::I64GeS);
    func.instruction(&Instruction::BrIf(1));

    // A separator precedes every pair but the first.
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::I32Const(sep));
    func.instruction(&Instruction::Call(io.print_str_idx));
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::LocalGet(handle));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(dict_key_idx));
    // Keys are stored as their raw value; a String key is a pool pointer.
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(io.print_str_idx));

    func.instruction(&Instruction::I32Const(colon));
    func.instruction(&Instruction::Call(io.print_str_idx));

    func.instruction(&Instruction::LocalGet(handle));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(dict_value_idx));
    match value_kind {
        LocalKind::String => {
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(io.print_str_idx));
        }
        LocalKind::Bool => {
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(io.print_bool_idx));
        }
        LocalKind::Float => {
            func.instruction(&Instruction::F64ReinterpretI64);
            func.instruction(&Instruction::Call(io.print_float_idx));
        }
        _ => {
            func.instruction(&Instruction::Call(io.print_int_idx));
        }
    }

    func.instruction(&Instruction::LocalGet(cursor));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::LocalSet(cursor));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::I32Const(close));
    func.instruction(&Instruction::Call(io.print_str_idx));
    let _ = async_helpers;
    Ok(())
}

/// Compiles an expression and emits its WebAssembly instructions, returning its result type.
#[allow(clippy::too_many_arguments)]
fn compile_expr(
    expr: &HirExpr,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    struct_depth: usize,
    call_depth: usize,
) -> Result<WasmType, WasmCompileError> {
    match expr {
        HirExpr::Literal(lit, span) => match lit {
            Literal::Int(raw) => {
                let val =
                    parse_int_literal(raw).ok_or_else(|| WasmCompileError::InvalidLiteral {
                        message: format!("invalid integer literal `{raw}`"),
                        span: *span,
                    })?;
                // Canon fixes the public `Int` at `±(2^53 - 1)` so a value is exact on
                // every backend. Wasm's `i64` would hold a wider literal the VM refuses
                // at runtime, which is a silent divergence rather than a capability.
                if !(-(1i64 << 53) + 1..=(1i64 << 53) - 1).contains(&val) {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "integer literal `{raw}` exceeds the `Int` range ±(2^53 - 1)"
                        ),
                        span: *span,
                    });
                }
                func.instruction(&Instruction::I64Const(val));
                Ok(WasmType::I64)
            }
            Literal::Float(raw) => {
                let val =
                    parse_float_literal(raw).ok_or_else(|| WasmCompileError::InvalidLiteral {
                        message: format!("invalid float literal `{raw}`"),
                        span: *span,
                    })?;
                func.instruction(&Instruction::F64Const(val.into()));
                Ok(WasmType::F64)
            }
            Literal::Bool(b) => {
                func.instruction(&Instruction::I32Const(if *b { 1 } else { 0 }));
                Ok(WasmType::I32)
            }
            Literal::String(text, _) => {
                if let Some(&offset) = static_strings.get(text) {
                    func.instruction(&Instruction::I32Const(offset));
                    Ok(WasmType::I32)
                } else {
                    Err(WasmCompileError::InvalidLiteral {
                        message: format!("unregistered static string `{text}`"),
                        span: *span,
                    })
                }
            }
            Literal::None => {
                func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                Ok(WasmType::I64)
            }
        },
        HirExpr::Identifier(name, span) => {
            if let Some(&(idx, ty, ref kind)) = locals.get(name) {
                if let LocalKind::Cell(value_ty, _) = kind {
                    func.instruction(&Instruction::LocalGet(idx));
                    emit_mem_load(func, *value_ty);
                    Ok(*value_ty)
                } else {
                    func.instruction(&Instruction::LocalGet(idx));
                    Ok(ty)
                }
            } else if let Some(&table_idx) = table_indices.get(name) {
                // A named function used as a value is a record too: the same type
                // `fn` expressions produce, with no environment.
                emit_closure_record(
                    func,
                    alloc_func_idx,
                    table_idx,
                    &[],
                    false,
                    locals[&format!("__env_new_{}", call_depth.min(7))].0,
                    locals[&format!("__rec_new_{}", call_depth.min(7))].0,
                    kind_tag(functions.return_kinds.get(name)),
                );
                Ok(WasmType::I32)
            } else if functions.contains_key(name) {
                func.instruction(&Instruction::I32Const(0));
                Ok(WasmType::I32)
            } else if let Some(&(global_idx, ty, _)) = functions.module_globals.get(name) {
                func.instruction(&Instruction::GlobalGet(global_idx));
                Ok(ty)
            } else if functions.declared_vars.contains(name) {
                // A captured binding in a nested scope is not addressable here; the
                // module-scope case is handled above through its global.
                func.instruction(&Instruction::I64Const(0));
                Ok(WasmType::I64)
            } else {
                Err(WasmCompileError::UnknownVariable {
                    name: name.clone(),
                    span: *span,
                })
            }
        }
        HirExpr::Fn(func_expr) => {
            // A closure value is a record: the table entry to call and the
            // environment of shared cells its body reads.
            let Some(anon_name) = anon_map.get(&func_expr.span).cloned() else {
                return Err(WasmCompileError::UnsupportedExpr {
                    message: "unregistered anonymous function".into(),
                    span: func_expr.span,
                });
            };
            let Some(&table_idx) = table_indices.get(&anon_name) else {
                return Err(WasmCompileError::UnsupportedExpr {
                    message: format!("anonymous function `{anon_name}` missing from table"),
                    span: func_expr.span,
                });
            };
            let body_name = if func_expr.is_async {
                format!("__async_body_{anon_name}")
            } else {
                anon_name.clone()
            };
            let captures = functions
                .captures
                .get(&body_name)
                .cloned()
                .unwrap_or_default();
            let mut cell_slots = Vec::with_capacity(captures.len());
            for (name, _, _) in &captures {
                match locals.get(name) {
                    Some(&(slot, _, LocalKind::Cell(..))) => cell_slots.push(slot),
                    _ => {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: format!(
                                "closure `{anon_name}` captures `{name}`, which this frame \
                                 does not hold in a shared cell; use --engine=vm"
                            ),
                            span: func_expr.span,
                        });
                    }
                }
            }
            let depth = call_depth.min(7);
            emit_closure_record(
                func,
                alloc_func_idx,
                table_idx,
                &cell_slots,
                false,
                locals[&format!("__env_new_{depth}")].0,
                locals[&format!("__rec_new_{depth}")].0,
                kind_tag(functions.return_kinds.get(&body_name)),
            );
            Ok(WasmType::I32)
        }
        HirExpr::Unary(op, inner, span) => {
            if matches!(
                infer_expr_kind(inner, locals, functions, table_indices, anon_map),
                LocalKind::Json
            ) {
                return Err(WasmCompileError::UnsupportedExpr {
                    message: "operations on a `json.parse` value are not implemented \
                             in the Wasm backend; use --engine=vm"
                        .into(),
                    span: *span,
                });
            }
            let inner_ty = compile_expr(
                inner,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            match op {
                UnaryOp::Neg => match inner_ty {
                    WasmType::I64 => {
                        func.instruction(&Instruction::I64Const(-1));
                        func.instruction(&Instruction::I64Mul);
                        Ok(WasmType::I64)
                    }
                    WasmType::F64 => {
                        func.instruction(&Instruction::F64Neg);
                        Ok(WasmType::F64)
                    }
                    WasmType::I32 => {
                        func.instruction(&Instruction::I32Const(-1));
                        func.instruction(&Instruction::I32Mul);
                        Ok(WasmType::I32)
                    }
                },
                UnaryOp::Pos => Ok(inner_ty),
                UnaryOp::Not => match inner_ty {
                    WasmType::I32 => {
                        func.instruction(&Instruction::I32Eqz);
                        Ok(WasmType::I32)
                    }
                    WasmType::I64 => {
                        func.instruction(&Instruction::I64Eqz);
                        Ok(WasmType::I32)
                    }
                    WasmType::F64 => Err(WasmCompileError::TypeMismatch {
                        expected: "Int or Bool".into(),
                        found: "Float".into(),
                        span: *span,
                    }),
                },
            }
        }
        HirExpr::Binary(op, left, right, span) => {
            // Operations on a tagged JSON tree beyond print/index/field/len
            // would need runtime tag dispatch the backend does not emit.
            {
                fn is_json_kind(kind: &LocalKind) -> bool {
                    match kind {
                        LocalKind::Cell(_, inner) | LocalKind::Nullable(inner) => {
                            is_json_kind(inner)
                        }
                        LocalKind::Json => true,
                        _ => false,
                    }
                }
                if is_json_kind(&infer_expr_kind(
                    left,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) || is_json_kind(&infer_expr_kind(
                    right,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "operations on a `json.parse` value are not implemented \
                                 in the Wasm backend; use --engine=vm"
                            .into(),
                        span: *span,
                    });
                }
            }
            if matches!(op, BinaryOp::Is | BinaryOp::IsNullable) {
                // A core conversion whose builtin name the program redeclares no longer
                // produces its nominal value, so the static kind of the operand is not
                // provable. The frontend's sema rejects the redeclaration, but this
                // backend is also reachable directly (the test surface), so it has to
                // refuse on its own rather than emit a wrong constant.
                if let HirExpr::Call(callee, _, _) = &**left
                    && let HirExpr::Identifier(callee_name, _) = &**callee
                    && matches!(
                        callee_name.as_str(),
                        "String" | "Int" | "Float" | "Bool" | "Byte" | "Bytes" | "Set"
                    )
                    && !functions.builtin_is_unshadowed(callee_name)
                {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "Wasm cannot prove the type of a call to a shadowed `{callee_name}`; use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                let kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                let HirExpr::Identifier(type_name, _) = &**right else {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message:
                            "Wasm type tests require an unshadowed static type; use --engine=vm"
                                .into(),
                        span: *span,
                    });
                };
                let fundamental = matches!(
                    type_name.as_str(),
                    "Int"
                        | "Float"
                        | "Bool"
                        | "Byte"
                        | "String"
                        | "List"
                        | "Dict"
                        | "Bytes"
                        | "Set"
                        | "Duration"
                );
                let nominal = structs.contains_key(type_name)
                    || structs.keys().any(|name| {
                        name.split_once('.')
                            .is_some_and(|(parent, _)| parent == type_name)
                    });
                if locals.contains_key(type_name)
                    || functions.contains_key(type_name)
                    || functions.global_bindings.contains(type_name)
                    || (fundamental && functions.declared_types.contains(type_name))
                    || !(fundamental || nominal)
                {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "Wasm cannot resolve a dynamic, aliased or shadowed type target; use --engine=vm".into(),
                        span: *span,
                    });
                }
                if kind == LocalKind::Unknown {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message:
                            "Wasm cannot prove the semantic type of this value; use --engine=vm"
                                .into(),
                        span: *span,
                    });
                }
                // `narrowed` is the static verdict; `runtime_none_check` asks the
                // emitted code to also rule out the `none` sentinel, which only a
                // nullable contract carries.
                let (narrowed, runtime_none_check) = match (&kind, type_name.as_str()) {
                    (LocalKind::Int, "Int")
                    | (LocalKind::Float, "Float")
                    | (LocalKind::Bool, "Bool")
                    | (LocalKind::String, "String")
                    | (LocalKind::List(_), "List")
                    | (LocalKind::Dict(..), "Dict")
                    | (LocalKind::Bytes, "Bytes") => (true, false),
                    (LocalKind::Struct(name), expected) => (
                        name == expected
                            || name
                                .split_once('.')
                                .is_some_and(|(parent, _)| parent == expected),
                        false,
                    ),
                    (LocalKind::None, _) => (*op == BinaryOp::IsNullable, false),
                    // A `T?` value is a `T` or `none`, so `is T` keeps the static
                    // answer and defers the sentinel to runtime.
                    (LocalKind::Nullable(inner), expected) => {
                        let inner_matches = match (&**inner, expected) {
                            (LocalKind::Int, "Int")
                            | (LocalKind::Float, "Float")
                            | (LocalKind::Bool, "Bool")
                            | (LocalKind::String, "String")
                            | (LocalKind::List(_), "List")
                            | (LocalKind::Dict(..), "Dict")
                            | (LocalKind::Bytes, "Bytes") => true,
                            (LocalKind::Struct(name), expected) => {
                                name == expected
                                    || name
                                        .split_once('.')
                                        .is_some_and(|(parent, _)| parent == expected)
                            }
                            _ => false,
                        };
                        (inner_matches, true)
                    }
                    _ => (false, false),
                };
                // Evaluate the left side once, preserving its effects, even for a constant proof.
                let left_ty = compile_expr(
                    left,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                if runtime_none_check && narrowed {
                    coerce_type(func, left_ty, WasmType::I64);
                    if matches!(&kind, LocalKind::Nullable(inner) if matches!(**inner, LocalKind::Int))
                    {
                        // An optional Int reserves `i64::MIN` for none; 0 is a value.
                        func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                        func.instruction(&Instruction::I64Ne);
                    } else {
                        func.instruction(&Instruction::I64Eqz);
                        func.instruction(&Instruction::I32Eqz);
                    }
                    return Ok(WasmType::I32);
                }
                func.instruction(&Instruction::Drop);
                func.instruction(&Instruction::I32Const(i32::from(narrowed)));
                return Ok(WasmType::I32);
            }

            let left_ty = infer_expr_type(left, locals, functions, structs, table_indices)?;
            let right_ty = infer_expr_type(right, locals, functions, structs, table_indices)?;

            match op {
                BinaryOp::Div => {
                    let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                    let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
                    if binary_pair_provably_invalid(BinaryOp::Div, &l_kind, &r_kind) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        return Ok(WasmType::F64);
                    }
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                    coerce_type(func, l_ty, WasmType::F64);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                    coerce_type(func, r_ty, WasmType::F64);
                    // Canon faults on a zero divisor; IEEE division would answer
                    // `inf` or `NaN` instead.
                    let divisor = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(divisor));
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::F64Const(0.0.into()));
                    func.instruction(&Instruction::F64Eq);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_DIV_ZERO);
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::F64Div);
                    Ok(WasmType::F64)
                }
                BinaryOp::IntDiv => {
                    let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                    let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
                    if binary_pair_provably_invalid(BinaryOp::IntDiv, &l_kind, &r_kind) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        return Ok(WasmType::I64);
                    }
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                    coerce_type(func, l_ty, WasmType::I64);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                    coerce_type(func, r_ty, WasmType::I64);
                    // Same zero divisor the VM faults on, with the canonical text
                    // instead of Wasmtime's bare `integer divide by zero`.
                    let divisor = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(divisor));
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::I64Eqz);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_DIV_ZERO);
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::I64DivS);
                    Ok(WasmType::I64)
                }
                BinaryOp::Mod => {
                    let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                    let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
                    if binary_pair_provably_invalid(BinaryOp::Mod, &l_kind, &r_kind) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        return Ok(WasmType::I64);
                    }
                    // Canon's `%` takes two Ints; a Float operand is a type fault.
                    for operand in [left, right] {
                        if matches!(
                            infer_expr_kind(operand, locals, functions, table_indices, anon_map),
                            LocalKind::Float
                        ) || statically_not_numeric(&infer_expr_kind(
                            operand,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        )) {
                            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        }
                    }
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                    coerce_type(func, l_ty, WasmType::I64);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                    coerce_type(func, r_ty, WasmType::I64);
                    let divisor = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(divisor));
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::I64Eqz);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_DIV_ZERO);
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::LocalGet(divisor));
                    func.instruction(&Instruction::I64RemS);
                    Ok(WasmType::I64)
                }
                BinaryOp::Add => {
                    let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                    let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
                    // The coercing branches below exist for an unresolved read; when
                    // both kinds are concrete the VM's rule is exact, and adding two
                    // pointers or widening a boolean was a silent wrong answer.
                    if binary_pair_provably_invalid(BinaryOp::Add, &l_kind, &r_kind) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        return Ok(WasmType::I64);
                    }
                    // `+` on two lists concatenates. Adding the two handles instead
                    // produced a number that was not a list at all. One side may still be
                    // an unresolved read (`r["items"]`); the other side's literal says
                    // it is a list, which is enough to choose concatenation.
                    let either_known_list = matches!(l_kind, LocalKind::List(_))
                        || matches!(r_kind, LocalKind::List(_));
                    let neither_is_scalar =
                        !matches!(l_kind, LocalKind::Int | LocalKind::Float | LocalKind::Bool)
                            && !matches!(
                                r_kind,
                                LocalKind::Int | LocalKind::Float | LocalKind::Bool
                            )
                            && !matches!(l_kind, LocalKind::String)
                            && !matches!(r_kind, LocalKind::String);
                    if either_known_list && neither_is_scalar {
                        let (concat_idx, _, _) = functions["__aipo_list_concat"];
                        let l_ty = compile_expr(
                            left,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                        coerce_type(func, l_ty, WasmType::I32);
                        let r_ty = compile_expr(
                            right,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                        coerce_type(func, r_ty, WasmType::I32);
                        func.instruction(&Instruction::Call(concat_idx));
                        return Ok(WasmType::I32);
                    }
                    if matches!(l_kind, LocalKind::String) || matches!(r_kind, LocalKind::String) {
                        let (str_concat_idx, _, _) = functions["__aipo_str_concat"];
                        let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                        let (bool_to_str_idx, _, _) = functions["__aipo_bool_to_str"];

                        let l_ty = compile_expr(
                            left,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                        match l_kind {
                            LocalKind::String => {
                                coerce_type(func, l_ty, WasmType::I32);
                            }
                            LocalKind::Int => {
                                coerce_type(func, l_ty, WasmType::I64);
                                func.instruction(&Instruction::Call(int_to_str_idx));
                            }
                            LocalKind::Bool => {
                                coerce_type(func, l_ty, WasmType::I32);
                                func.instruction(&Instruction::Call(bool_to_str_idx));
                            }
                            _ => {
                                if l_ty == WasmType::I64 {
                                    func.instruction(&Instruction::Call(int_to_str_idx));
                                } else {
                                    coerce_type(func, l_ty, WasmType::I32);
                                }
                            }
                        }

                        let r_ty = compile_expr(
                            right,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                        match r_kind {
                            LocalKind::String => {
                                coerce_type(func, r_ty, WasmType::I32);
                            }
                            LocalKind::Int => {
                                coerce_type(func, r_ty, WasmType::I64);
                                func.instruction(&Instruction::Call(int_to_str_idx));
                            }
                            LocalKind::Bool => {
                                coerce_type(func, r_ty, WasmType::I32);
                                func.instruction(&Instruction::Call(bool_to_str_idx));
                            }
                            _ => {
                                if r_ty == WasmType::I64 {
                                    func.instruction(&Instruction::Call(int_to_str_idx));
                                } else {
                                    coerce_type(func, r_ty, WasmType::I32);
                                }
                            }
                        }

                        func.instruction(&Instruction::Call(str_concat_idx));
                        return Ok(WasmType::I32);
                    }

                    let target_ty = if left_ty == WasmType::F64 || right_ty == WasmType::F64 {
                        WasmType::F64
                    } else {
                        WasmType::I64
                    };
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                    coerce_type(func, l_ty, target_ty);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                    coerce_type(func, r_ty, target_ty);

                    if target_ty == WasmType::F64 {
                        func.instruction(&Instruction::F64Add);
                    } else {
                        func.instruction(&Instruction::I64Add);
                    }
                    Ok(target_ty)
                }
                BinaryOp::Sub | BinaryOp::Mul => {
                    // `"ab" * 3` is a VM type fault; subtracting or multiplying
                    // string handles would print an address instead.
                    for operand in [left, right] {
                        if statically_not_numeric(&infer_expr_kind(
                            operand,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        )) {
                            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        }
                    }
                    let target_ty = if left_ty == WasmType::F64 || right_ty == WasmType::F64 {
                        WasmType::F64
                    } else {
                        WasmType::I64
                    };
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, l_ty, target_ty);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, target_ty);

                    match (op, target_ty) {
                        (BinaryOp::Sub, WasmType::F64) => func.instruction(&Instruction::F64Sub),
                        (BinaryOp::Sub, _) => func.instruction(&Instruction::I64Sub),
                        (BinaryOp::Mul, WasmType::F64) => func.instruction(&Instruction::F64Mul),
                        (BinaryOp::Mul, _) => func.instruction(&Instruction::I64Mul),
                        // The enclosing match accepts only these three operators;
                        // reaching here means the lowering and this arm disagree, which
                        // is a compiler defect reported as a diagnostic, never a panic.
                        (other, _) => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: format!(
                                    "compound assignment with `{other:?}` reached the Wasm backend"
                                ),
                                span: *span,
                            });
                        }
                    };
                    Ok(target_ty)
                }
                BinaryOp::Equal
                | BinaryOp::NotEqual
                | BinaryOp::Less
                | BinaryOp::LessEqual
                | BinaryOp::Greater
                | BinaryOp::GreaterEqual => {
                    let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
                    let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
                    // Ordering a boolean, `none` or a pointer against a number was a
                    // silent answer where the VM faults.
                    if matches!(
                        op,
                        BinaryOp::Less
                            | BinaryOp::LessEqual
                            | BinaryOp::Greater
                            | BinaryOp::GreaterEqual
                    ) && binary_pair_provably_invalid(*op, &l_kind, &r_kind)
                    {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        return Ok(WasmType::I32);
                    }
                    if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual) {
                        let none_on_right = matches!(r_kind, LocalKind::None);
                        let none_on_left = matches!(l_kind, LocalKind::None);
                        // `none` is a singleton, so a value the compiler proved is
                        // not optional can only be unequal to it; the raw zero compare
                        // said `0 == none` was true.
                        if none_on_left ^ none_on_right {
                            let other = if none_on_right { left } else { right };
                            let other_kind = if none_on_right { &l_kind } else { &r_kind };
                            let optional_int = matches!(
                                other_kind,
                                LocalKind::Nullable(inner) if matches!(**inner, LocalKind::Int)
                            );
                            let proven_not_none = !optional_int
                                && !matches!(
                                    other_kind,
                                    LocalKind::Unknown | LocalKind::None | LocalKind::Nullable(_)
                                );
                            let ty = compile_expr(
                                other,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            if optional_int {
                                // The optional Int sentinel; 0 is a real index.
                                coerce_type(func, ty, WasmType::I64);
                                func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                                func.instruction(&Instruction::I64Eq);
                            } else if proven_not_none {
                                func.instruction(&Instruction::Drop);
                                func.instruction(&Instruction::I32Const(0));
                            } else {
                                // Every other optional is a null pointer (0), so the
                                // test happens in the value's own width. Comparing in
                                // `i64` made a widened pointer miss the sentinel.
                                match ty {
                                    WasmType::F64 => {
                                        func.instruction(&Instruction::F64Const(0.0.into()));
                                        func.instruction(&Instruction::F64Eq);
                                    }
                                    WasmType::I32 => {
                                        func.instruction(&Instruction::I32Eqz);
                                    }
                                    WasmType::I64 => {
                                        // A parameter local widened to `i64` holds
                                        // `none` either as zero or as the sentinel,
                                        // depending on where the value came from.
                                        let scratch =
                                            locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                                        func.instruction(&Instruction::LocalSet(scratch));
                                        func.instruction(&Instruction::LocalGet(scratch));
                                        func.instruction(&Instruction::I64Eqz);
                                        func.instruction(&Instruction::LocalGet(scratch));
                                        func.instruction(&Instruction::I64Const(
                                            crate::runtime::NONE_I64,
                                        ));
                                        func.instruction(&Instruction::I64Eq);
                                        func.instruction(&Instruction::I32Or);
                                    }
                                }
                            }
                            if *op == BinaryOp::NotEqual {
                                func.instruction(&Instruction::I32Eqz);
                            }
                            return Ok(WasmType::I32);
                        }
                    }
                    if matches!(l_kind, LocalKind::String)
                        && matches!(r_kind, LocalKind::String)
                        && matches!(op, BinaryOp::Equal | BinaryOp::NotEqual)
                    {
                        let (str_eq_idx, _, _) = functions["__aipo_str_eq"];
                        let l_ty = compile_expr(
                            left,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, l_ty, WasmType::I32);
                        let r_ty = compile_expr(
                            right,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        func.instruction(&Instruction::Call(str_eq_idx));
                        if *op == BinaryOp::NotEqual {
                            func.instruction(&Instruction::I32Eqz);
                        }
                        return Ok(WasmType::I32);
                    }

                    // String order is byte order; comparing the two handles as
                    // integers ordered them by allocation address.
                    if matches!(l_kind, LocalKind::String)
                        && matches!(r_kind, LocalKind::String)
                        && matches!(
                            op,
                            BinaryOp::Less
                                | BinaryOp::LessEqual
                                | BinaryOp::Greater
                                | BinaryOp::GreaterEqual
                        )
                    {
                        let (str_cmp_idx, _, _) = functions["__aipo_str_cmp"];
                        let l_ty = compile_expr(
                            left,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, l_ty, WasmType::I32);
                        let r_ty = compile_expr(
                            right,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        func.instruction(&Instruction::Call(str_cmp_idx));
                        func.instruction(&Instruction::I32Const(0));
                        match op {
                            BinaryOp::Less => func.instruction(&Instruction::I32LtS),
                            BinaryOp::LessEqual => func.instruction(&Instruction::I32LeS),
                            BinaryOp::Greater => func.instruction(&Instruction::I32GtS),
                            _ => func.instruction(&Instruction::I32GeS),
                        };
                        return Ok(WasmType::I32);
                    }

                    // Structs compare by value, not by address: `left == right`
                    // asks whether the two instances hold the same fields. The
                    // layouts are known, so the comparison is unrolled per field
                    // instead of allocating a runtime walker.
                    if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual)
                        && matches!(l_kind, LocalKind::Struct(_))
                        && matches!(r_kind, LocalKind::Struct(_))
                    {
                        let layout = match (&l_kind, &r_kind) {
                            (LocalKind::Struct(a), LocalKind::Struct(b)) if a == b => {
                                structs.get(a)
                            }
                            _ => None,
                        };
                        if let Some(layout) = layout {
                            let mut ordered: Vec<(u32, WasmType)> =
                                layout.fields.values().copied().collect();
                            ordered.sort_unstable_by_key(|(offset, _)| *offset);

                            let left_ptr = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                            let right_ptr =
                                locals[&format!("__call_temp_{}", (call_depth + 1).min(7))].0;

                            let l_ty = compile_expr(
                                left,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, l_ty, WasmType::I32);
                            func.instruction(&Instruction::LocalSet(left_ptr));
                            let r_ty = compile_expr(
                                right,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, r_ty, WasmType::I32);
                            func.instruction(&Instruction::LocalSet(right_ptr));

                            if ordered.is_empty() {
                                func.instruction(&Instruction::I32Const(1));
                            } else {
                                for (position, (offset, field_ty)) in ordered.iter().enumerate() {
                                    func.instruction(&Instruction::LocalGet(left_ptr));
                                    match field_ty {
                                        WasmType::F64 => {
                                            func.instruction(&Instruction::F64Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 3,
                                                memory_index: 0,
                                            }))
                                        }
                                        WasmType::I32 => {
                                            func.instruction(&Instruction::I32Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 2,
                                                memory_index: 0,
                                            }))
                                        }
                                        WasmType::I64 => {
                                            func.instruction(&Instruction::I64Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 3,
                                                memory_index: 0,
                                            }))
                                        }
                                    };
                                    func.instruction(&Instruction::LocalGet(right_ptr));
                                    match field_ty {
                                        WasmType::F64 => {
                                            func.instruction(&Instruction::F64Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 3,
                                                memory_index: 0,
                                            }))
                                        }
                                        WasmType::I32 => {
                                            func.instruction(&Instruction::I32Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 2,
                                                memory_index: 0,
                                            }))
                                        }
                                        WasmType::I64 => {
                                            func.instruction(&Instruction::I64Load(MemArg {
                                                offset: u64::from(*offset),
                                                align: 3,
                                                memory_index: 0,
                                            }))
                                        }
                                    };
                                    match field_ty {
                                        WasmType::F64 => {
                                            func.instruction(&Instruction::F64Eq);
                                        }
                                        WasmType::I32 => {
                                            func.instruction(&Instruction::I32Eq);
                                        }
                                        WasmType::I64 => {
                                            func.instruction(&Instruction::I64Eq);
                                        }
                                    }
                                    // Accumulate after each field comparison so the stack
                                    // always holds exactly one running boolean.
                                    if position > 0 {
                                        func.instruction(&Instruction::I32And);
                                    }
                                }
                            }
                            if *op == BinaryOp::NotEqual {
                                func.instruction(&Instruction::I32Eqz);
                            }
                            return Ok(WasmType::I32);
                        }
                    }

                    let compare_ty = if left_ty == WasmType::F64 || right_ty == WasmType::F64 {
                        WasmType::F64
                    } else {
                        WasmType::I64
                    };
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &l_kind, l_ty, locals, call_depth);
                    coerce_type(func, l_ty, compare_ty);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_none_guard(func, &r_kind, r_ty, locals, call_depth);
                    coerce_type(func, r_ty, compare_ty);

                    match (op, compare_ty) {
                        (BinaryOp::Equal, WasmType::F64) => func.instruction(&Instruction::F64Eq),
                        (BinaryOp::Equal, _) => func.instruction(&Instruction::I64Eq),
                        (BinaryOp::NotEqual, WasmType::F64) => {
                            func.instruction(&Instruction::F64Ne)
                        }
                        (BinaryOp::NotEqual, _) => func.instruction(&Instruction::I64Ne),
                        (BinaryOp::Less, WasmType::F64) => func.instruction(&Instruction::F64Lt),
                        (BinaryOp::Less, _) => func.instruction(&Instruction::I64LtS),
                        (BinaryOp::LessEqual, WasmType::F64) => {
                            func.instruction(&Instruction::F64Le)
                        }
                        (BinaryOp::LessEqual, _) => func.instruction(&Instruction::I64LeS),
                        (BinaryOp::Greater, WasmType::F64) => func.instruction(&Instruction::F64Gt),
                        (BinaryOp::Greater, _) => func.instruction(&Instruction::I64GtS),
                        (BinaryOp::GreaterEqual, WasmType::F64) => {
                            func.instruction(&Instruction::F64Ge)
                        }
                        (BinaryOp::GreaterEqual, _) => func.instruction(&Instruction::I64GeS),
                        (other, _) => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: format!(
                                    "comparison `{other:?}` reached the Wasm backend outside its accepted set"
                                ),
                                span: *span,
                            });
                        }
                    };
                    Ok(WasmType::I32)
                }
                BinaryOp::And => {
                    compile_logical_short_circuit(
                        left,
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                        false,
                    )?;
                    Ok(WasmType::I32)
                }
                BinaryOp::Or => {
                    compile_logical_short_circuit(
                        left,
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                        true,
                    )?;
                    Ok(WasmType::I32)
                }
                BinaryOp::Range => {
                    let l_ty = compile_expr(
                        left,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, l_ty, WasmType::I64);
                    let r_ty = compile_expr(
                        right,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I64);
                    let (range_fn_idx, _, _) = functions["__aipo_range_new"];
                    func.instruction(&Instruction::Call(range_fn_idx));
                    Ok(WasmType::I32)
                }
                other => Err(WasmCompileError::UnsupportedExpr {
                    message: format!("operator `{other:?}` is not yet supported in Wasm backend"),
                    span: *span,
                }),
            }
        }
        HirExpr::If(cond, then_expr, else_expr, _) => {
            let res_ty = infer_expr_type(then_expr, locals, functions, structs, table_indices)?;
            let cond_ty = compile_expr(
                cond,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_to_bool(func, cond_ty);

            control_stack.push(ControlFrame::Block);
            func.instruction(&Instruction::If(BlockType::Result(res_ty.into())));

            let t_ty = compile_expr(
                then_expr,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_type(func, t_ty, res_ty);

            func.instruction(&Instruction::Else);

            let e_ty = compile_expr(
                else_expr,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_type(func, e_ty, res_ty);

            control_stack.pop();
            func.instruction(&Instruction::End);

            Ok(res_ty)
        }
        HirExpr::Call(callee, args, span) => {
            // Case 0: Built-in host I/O call: `print`, `println`, `io.print`, `io.println`
            let (is_io_call, is_println) = match &**callee {
                HirExpr::Identifier(name, _) if name == "print" => (true, false),
                HirExpr::Identifier(name, _) if name == "println" => (true, true),
                HirExpr::Dot(base, member, _) if member == "print" || member == "println" => {
                    if let HirExpr::Identifier(base_name, _) = &**base {
                        if base_name == "io" {
                            (true, member == "println")
                        } else {
                            (false, false)
                        }
                    } else {
                        (false, false)
                    }
                }
                _ => (false, false),
            };

            if is_io_call && let Some(io) = async_helpers.host_io {
                for arg in args {
                    compile_print_arg(
                        &arg.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                        io,
                    )?;
                }
                if is_println {
                    func.instruction(&Instruction::Call(io.println_idx));
                }
                func.instruction(&Instruction::I64Const(0));
                return Ok(WasmType::I64);
            }

            // Case 0.4: Global `len(value)` builtin. The Wasm backend already
            // implements the `.len` property for every supported container;
            // lowering the call to that property keeps one implementation.
            if let HirExpr::Identifier(name, _) = &**callee
                && name == "len"
                && args.len() == 1
                && args[0].name.is_none()
                && functions.builtin_is_unshadowed(name)
            {
                let prop = HirExpr::Dot(Box::new(args[0].value.clone()), "len".to_string(), *span);
                return compile_expr(
                    &prop,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                );
            }

            // Case 0.45: Global `fail(value)` native. Sets the hybrid failure status/message
            // and yields a zero default so callers can propagate or `or_else`.
            if let HirExpr::Identifier(name, _) = &**callee
                && name == "fail"
                && args.len() == 1
                && args[0].name.is_none()
                && functions.builtin_is_unshadowed(name)
            {
                let arg = &args[0].value;
                let arg_ty = compile_expr(
                    arg,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                // If the argument is a string pointer, store it as the message;
                // otherwise render is not available, so store 0 (or the provided i32).
                coerce_type(func, arg_ty, WasmType::I32);
                func.instruction(&Instruction::GlobalSet(
                    async_helpers.fail_globals.message_idx,
                ));
                func.instruction(&Instruction::I32Const(1));
                func.instruction(&Instruction::GlobalSet(
                    async_helpers.fail_globals.status_idx,
                ));
                // `fail(...)` announces a pending failure through the globals; it
                // still has to leave a value on the stack, because the caller may
                // place it in an expression slot (`if` result, `return` operand,
                // argument). The value is a zero of the result representation and
                // is never observed, since every boundary checks the flag first.
                func.instruction(&Instruction::I64Const(0));
                return Ok(WasmType::I64);
            }

            // Case 0.45b: Prelude `copy` / `same` / `some`.
            //
            // `copy` is a shallow clone: lists and dicts get their own buffer,
            // bytes are copied (mutable), structs copy their words, and every
            // other value is immutable enough to share. `same` is identity for
            // handles (content for strings) and equality for primitives.
            // `some` reads the same sentinels the nullable guards use.
            if let HirExpr::Identifier(name, _) = &**callee
                && matches!(name.as_str(), "copy" | "same" | "some")
                && args.iter().all(|a| a.name.is_none())
                && functions.builtin_is_unshadowed(name)
            {
                fn unwrap_cell(kind: &LocalKind) -> &LocalKind {
                    match kind {
                        LocalKind::Cell(_, inner) => unwrap_cell(inner),
                        other => other,
                    }
                }
                if name == "copy" {
                    if args.len() != 1 {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        func.instruction(&Instruction::I64Const(0));
                        return Ok(WasmType::I64);
                    }
                    let arg_kind =
                        infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                    let inner = unwrap_cell(&arg_kind).clone();
                    let arg_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    return Ok(match &inner {
                        LocalKind::Unknown => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "`copy` of a value whose kind is not known; \
                                         use --engine=vm"
                                    .into(),
                                span: *span,
                            });
                        }
                        LocalKind::List(_) => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            let (idx, _, _) = functions["__aipo_list_clone"];
                            func.instruction(&Instruction::Call(idx));
                            WasmType::I32
                        }
                        LocalKind::Dict(..) => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            let (idx, _, _) = functions["__aipo_dict_clone"];
                            func.instruction(&Instruction::Call(idx));
                            WasmType::I32
                        }
                        LocalKind::Bytes => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::I32Const(0));
                            func.instruction(&Instruction::I32Const(i32::MAX));
                            let (idx, _, _) = functions["__aipo_bytes_slice"];
                            func.instruction(&Instruction::Call(idx));
                            WasmType::I32
                        }
                        LocalKind::Struct(s_name) => {
                            let Some(layout) = structs.get(s_name).cloned() else {
                                return Err(WasmCompileError::UnsupportedExpr {
                                    message: format!(
                                        "`copy` of struct `{s_name}` without a layout; \
                                         use --engine=vm"
                                    ),
                                    span: *span,
                                });
                            };
                            coerce_type(func, arg_ty, WasmType::I32);
                            let base_temp = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                            func.instruction(&Instruction::LocalSet(base_temp));
                            let target_temp =
                                locals[&format!("__struct_temp_{}", struct_depth.min(7))].0;
                            func.instruction(&Instruction::I32Const(layout.size as i32));
                            func.instruction(&Instruction::Call(alloc_func_idx));
                            func.instruction(&Instruction::LocalSet(target_temp));
                            for word in 0..layout.size.div_ceil(8) {
                                let offset = (word * 8) as u64;
                                func.instruction(&Instruction::LocalGet(target_temp));
                                func.instruction(&Instruction::LocalGet(base_temp));
                                func.instruction(&Instruction::I64Load(MemArg {
                                    offset,
                                    align: 3,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::I64Store(MemArg {
                                    offset,
                                    align: 3,
                                    memory_index: 0,
                                }));
                            }
                            func.instruction(&Instruction::LocalGet(target_temp));
                            WasmType::I32
                        }
                        _ => arg_ty,
                    });
                }
                if name == "some" {
                    if args.len() != 1 {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        func.instruction(&Instruction::I32Const(0));
                        return Ok(WasmType::I32);
                    }
                    let arg_kind =
                        infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                    let kind = unwrap_cell(&arg_kind).clone();
                    let arg_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    match &kind {
                        LocalKind::None => {
                            func.instruction(&Instruction::Drop);
                            func.instruction(&Instruction::I32Const(0));
                        }
                        LocalKind::Nullable(inner) => match &**inner {
                            LocalKind::Int => {
                                coerce_type(func, arg_ty, WasmType::I64);
                                func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                                func.instruction(&Instruction::I64Ne);
                            }
                            LocalKind::Float => {
                                coerce_type(func, arg_ty, WasmType::F64);
                                func.instruction(&Instruction::I64ReinterpretF64);
                                func.instruction(&Instruction::I64Const(
                                    crate::runtime::FLOAT_NONE_BITS,
                                ));
                                func.instruction(&Instruction::I64Ne);
                            }
                            LocalKind::Bool => {
                                coerce_type(func, arg_ty, WasmType::I32);
                                func.instruction(&Instruction::I32Const(2));
                                func.instruction(&Instruction::I32Ne);
                            }
                            LocalKind::String
                            | LocalKind::List(_)
                            | LocalKind::Dict(..)
                            | LocalKind::Bytes
                            | LocalKind::Struct(_)
                            | LocalKind::Fn(_)
                            | LocalKind::Task
                            | LocalKind::Range => {
                                coerce_type(func, arg_ty, WasmType::I32);
                                func.instruction(&Instruction::I32Eqz);
                                func.instruction(&Instruction::I32Eqz);
                            }
                            _ => {
                                return Err(WasmCompileError::UnsupportedExpr {
                                    message: "`some` of a value whose kind is not known; \
                                             use --engine=vm"
                                        .into(),
                                    span: *span,
                                });
                            }
                        },
                        LocalKind::Unknown => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "`some` of a value whose kind is not known; \
                                         use --engine=vm"
                                    .into(),
                                span: *span,
                            });
                        }
                        _ => {
                            func.instruction(&Instruction::Drop);
                            func.instruction(&Instruction::I32Const(1));
                        }
                    }
                    return Ok(WasmType::I32);
                }
                // `same`
                if args.len() != 2 {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                #[derive(PartialEq)]
                enum Family {
                    Handle,
                    Int,
                    Float,
                    Bool,
                    None,
                    Unknown,
                }
                fn family(kind: &LocalKind) -> Family {
                    match kind {
                        LocalKind::Cell(_, inner) | LocalKind::Nullable(inner) => family(inner),
                        LocalKind::String
                        | LocalKind::List(_)
                        | LocalKind::Dict(..)
                        | LocalKind::Bytes
                        | LocalKind::Json
                        | LocalKind::Struct(_)
                        | LocalKind::Fn(_)
                        | LocalKind::Task
                        | LocalKind::Range => Family::Handle,
                        LocalKind::Int => Family::Int,
                        LocalKind::Float => Family::Float,
                        LocalKind::Bool => Family::Bool,
                        LocalKind::None => Family::None,
                        LocalKind::Unknown => Family::Unknown,
                    }
                }
                let kind_a =
                    infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                let kind_b =
                    infer_expr_kind(&args[1].value, locals, functions, table_indices, anon_map);
                let (fa, fb) = (family(&kind_a), family(&kind_b));
                let both_strings = matches!(
                    unwrap_cell(&kind_a),
                    LocalKind::String | LocalKind::Nullable(_)
                ) && matches!(
                    unwrap_cell(&kind_b),
                    LocalKind::String | LocalKind::Nullable(_)
                ) && matches!(unwrap_cell(&kind_a), LocalKind::String)
                    && matches!(unwrap_cell(&kind_b), LocalKind::String);
                let mut compile_arg = |func: &mut Function,
                                       arg: &aipo_hir::HirCallArg,
                                       depth: usize,
                                       _call_depth: usize|
                 -> Result<WasmType, WasmCompileError> {
                    compile_expr(
                        &arg.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        depth,
                    )
                };
                if fa == fb && fa != Family::Unknown {
                    match fa {
                        Family::Handle => {
                            let depth = call_depth.min(7);
                            let t0 = locals[&format!("__i32_temp_{depth}")].0;
                            let t1 = locals[&format!("__i32_temp_{}", (depth + 1).min(7))].0;
                            let a_ty = compile_arg(func, &args[0], depth, call_depth)?;
                            coerce_type(func, a_ty, WasmType::I32);
                            func.instruction(&Instruction::LocalSet(t0));
                            let b_ty = compile_arg(func, &args[1], depth, call_depth)?;
                            coerce_type(func, b_ty, WasmType::I32);
                            func.instruction(&Instruction::LocalSet(t1));
                            func.instruction(&Instruction::LocalGet(t0));
                            func.instruction(&Instruction::LocalGet(t1));
                            if both_strings {
                                let (eq_idx, _, _) = functions["__aipo_str_eq"];
                                func.instruction(&Instruction::Call(eq_idx));
                                func.instruction(&Instruction::LocalGet(t0));
                                func.instruction(&Instruction::LocalGet(t1));
                                func.instruction(&Instruction::I32Eq);
                                func.instruction(&Instruction::I32Or);
                            } else {
                                func.instruction(&Instruction::I32Eq);
                            }
                        }
                        Family::Int => {
                            let a_ty = compile_arg(func, &args[0], call_depth, call_depth)?;
                            coerce_type(func, a_ty, WasmType::I64);
                            let b_ty = compile_arg(func, &args[1], call_depth, call_depth)?;
                            coerce_type(func, b_ty, WasmType::I64);
                            func.instruction(&Instruction::I64Eq);
                        }
                        Family::Float => {
                            let a_ty = compile_arg(func, &args[0], call_depth, call_depth)?;
                            coerce_type(func, a_ty, WasmType::F64);
                            let b_ty = compile_arg(func, &args[1], call_depth, call_depth)?;
                            coerce_type(func, b_ty, WasmType::F64);
                            func.instruction(&Instruction::F64Eq);
                        }
                        Family::Bool => {
                            let a_ty = compile_arg(func, &args[0], call_depth, call_depth)?;
                            coerce_type(func, a_ty, WasmType::I32);
                            let b_ty = compile_arg(func, &args[1], call_depth, call_depth)?;
                            coerce_type(func, b_ty, WasmType::I32);
                            func.instruction(&Instruction::I32Eq);
                        }
                        Family::None => {
                            compile_arg(func, &args[0], call_depth, call_depth)?;
                            func.instruction(&Instruction::Drop);
                            compile_arg(func, &args[1], call_depth, call_depth)?;
                            func.instruction(&Instruction::Drop);
                            func.instruction(&Instruction::I32Const(1));
                        }
                        Family::Unknown => unreachable!("guarded above"),
                    }
                    return Ok(WasmType::I32);
                }
                if fa == Family::Unknown || fb == Family::Unknown {
                    // ABI comparison: handles extend, scalars travel raw.
                    let depth = call_depth.min(7);
                    let t0 = locals[&format!("__i64_temp_{depth}")].0;
                    let a_ty = compile_arg(func, &args[0], depth, call_depth)?;
                    emit_to_abi(func, a_ty);
                    func.instruction(&Instruction::LocalSet(t0));
                    let b_ty = compile_arg(func, &args[1], depth, call_depth)?;
                    emit_to_abi(func, b_ty);
                    func.instruction(&Instruction::LocalGet(t0));
                    func.instruction(&Instruction::I64Eq);
                    return Ok(WasmType::I32);
                }
                compile_arg(func, &args[0], call_depth, call_depth)?;
                func.instruction(&Instruction::Drop);
                compile_arg(func, &args[1], call_depth, call_depth)?;
                func.instruction(&Instruction::Drop);
                func.instruction(&Instruction::I32Const(0));
                return Ok(WasmType::I32);
            }

            // Case 0.46b: `encoding.<fn>(...)` module calls.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "encoding"
                && !locals.contains_key(mod_name)
            {
                let known = matches!(
                    method_name.as_str(),
                    "base64_encode"
                        | "base64_decode"
                        | "base64url_encode"
                        | "base64url_decode"
                        | "hex_encode"
                        | "hex_decode"
                        | "utf8_encode"
                        | "utf8_decode"
                );
                if !known {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "`encoding.{method_name}` is not implemented in the Wasm backend; \
                             use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                if args.len() != 1 {
                    // Canon faults on the wrong argument count, and the count is
                    // known here, so the program cannot do anything else.
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                let arg_kind =
                    infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                let rejects = match method_name.as_str() {
                    // `utf8_encode` takes a String; `utf8_decode` takes Bytes.
                    "utf8_encode" => statically_not_string(&arg_kind),
                    "utf8_decode" => statically_not_bytes(&arg_kind),
                    // The base64 and hex encoders take either text or bytes.
                    "base64_encode" | "base64url_encode" | "hex_encode" => {
                        statically_not_text_or_bytes(&arg_kind)
                    }
                    // Every decoder takes text.
                    _ => statically_not_string(&arg_kind),
                };
                if rejects {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                }
                let arg_ty = compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, arg_ty, WasmType::I32);
                match method_name.as_str() {
                    "hex_encode" => {
                        let (idx, _, _) = functions["__aipo_hex_encode"];
                        func.instruction(&Instruction::Call(idx));
                    }
                    "base64_encode" | "base64url_encode" => {
                        // `url` selects the URL-safe alphabet, which canon leaves
                        // unpadded.
                        let url = i32::from(method_name == "base64url_encode");
                        func.instruction(&Instruction::I32Const(url));
                        let (idx, _, _) = functions["__aipo_base64_encode"];
                        func.instruction(&Instruction::Call(idx));
                    }
                    "utf8_encode" => {
                        // A `Bytes` is mutable, so the text is copied.
                        func.instruction(&Instruction::I32Const(0));
                        func.instruction(&Instruction::I32Const(i32::MAX));
                        let (idx, _, _) = functions["__aipo_bytes_slice"];
                        func.instruction(&Instruction::Call(idx));
                    }
                    "hex_decode" => {
                        let (idx, _, _) = functions["__aipo_hex_decode"];
                        func.instruction(&Instruction::Call(idx));
                    }
                    "base64_decode" | "base64url_decode" => {
                        let (idx, _, _) = functions["__aipo_base64_decode"];
                        func.instruction(&Instruction::Call(idx));
                    }
                    _ => {
                        let (idx, _, _) = functions["__aipo_utf8_decode"];
                        func.instruction(&Instruction::Call(idx));
                    }
                }
                return Ok(WasmType::I32);
            }

            // Case 0.46c: `log.<level>(...)` module calls.
            //
            // Canon writes one line (`[INFO] message {fields}`) and answers
            // `none`. The pieces go straight to the host print imports, the
            // same way `io.println` renders its argument; a fields dict prints
            // bare, any other fields value is wrapped in braces.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "log"
                && !locals.contains_key(mod_name)
                && matches!(
                    method_name.as_str(),
                    "trace" | "debug" | "info" | "warning" | "error"
                )
            {
                if !(1..=2).contains(&args.len()) {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I64Const(0));
                    return Ok(WasmType::I64);
                }
                let Some(io) = async_helpers.host_io else {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "`log` call in a module compiled without the I/O import; \
                                 use --engine=vm"
                            .into(),
                        span: *span,
                    });
                };
                let prefix = format!("[{}] ", method_name.to_uppercase());
                func.instruction(&Instruction::I32Const(
                    static_strings.get(&prefix).copied().unwrap_or_default(),
                ));
                func.instruction(&Instruction::Call(io.print_str_idx));
                compile_print_arg(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                    io,
                )?;
                if args.len() == 2 {
                    func.instruction(&Instruction::I32Const(
                        static_strings.get(" ").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::Call(io.print_str_idx));
                    let fields_is_dict = matches!(
                        infer_expr_kind(&args[1].value, locals, functions, table_indices, anon_map),
                        LocalKind::Dict(..)
                    );
                    if !fields_is_dict {
                        func.instruction(&Instruction::I32Const(
                            static_strings.get("{").copied().unwrap_or_default(),
                        ));
                        func.instruction(&Instruction::Call(io.print_str_idx));
                    }
                    compile_print_arg(
                        &args[1].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                        io,
                    )?;
                    if !fields_is_dict {
                        func.instruction(&Instruction::I32Const(
                            static_strings.get("}").copied().unwrap_or_default(),
                        ));
                        func.instruction(&Instruction::Call(io.print_str_idx));
                    }
                }
                func.instruction(&Instruction::Call(io.println_idx));
                func.instruction(&Instruction::I64Const(0));
                return Ok(WasmType::I64);
            }

            // Case 0.46d: `path.<fn>(...)` module calls.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "path"
                && !locals.contains_key(mod_name)
            {
                let known = matches!(
                    method_name.as_str(),
                    "join" | "normalize" | "is_absolute" | "basename" | "dirname" | "ext"
                );
                if !known {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "`path.{method_name}` is not implemented in the Wasm backend; \
                             use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                let arity_ok = match method_name.as_str() {
                    "join" => true,
                    "basename" => matches!(args.len(), 1 | 2),
                    _ => args.len() == 1,
                };
                if !arity_ok {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                if method_name != "join" {
                    for argument in args {
                        if statically_not_string(&infer_expr_kind(
                            &argument.value,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        )) {
                            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        }
                    }
                    let arg_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, arg_ty, WasmType::I32);
                    match method_name.as_str() {
                        "is_absolute" => {
                            let (idx, _, _) = functions["__aipo_path_is_absolute"];
                            func.instruction(&Instruction::Call(idx));
                        }
                        "normalize" => {
                            let (idx, _, _) = functions["__aipo_path_normalize"];
                            func.instruction(&Instruction::Call(idx));
                        }
                        "dirname" => {
                            let (idx, _, _) = functions["__aipo_path_dirname"];
                            func.instruction(&Instruction::Call(idx));
                        }
                        "ext" => {
                            let (idx, _, _) = functions["__aipo_path_ext"];
                            func.instruction(&Instruction::Call(idx));
                        }
                        _ => {
                            // `basename`: the optional suffix defaults to "".
                            if args.len() == 2 {
                                let ext_ty = compile_expr(
                                    &args[1].value,
                                    func,
                                    locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                coerce_type(func, ext_ty, WasmType::I32);
                            } else {
                                func.instruction(&Instruction::I32Const(
                                    static_strings.get("").copied().unwrap_or_default(),
                                ));
                            }
                            let (idx, _, _) = functions["__aipo_path_basename"];
                            func.instruction(&Instruction::Call(idx));
                        }
                    }
                    return Ok(WasmType::I32);
                }
                // `join`: flatten string and list-of-string arguments into one
                // parts list for the helper.
                for argument in args {
                    if statically_not_string_or_list(&infer_expr_kind(
                        &argument.value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    )) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    }
                }
                let depth = call_depth.min(7);
                let parts_temp = locals[&format!("__i32_temp_{depth}")].0;
                let elem_temp = locals[&format!("__i32_temp_{}", (depth + 1).min(7))].0;
                let idx_temp = locals[&format!("__i64_temp_{}", (depth + 2).min(7))].0;
                let (list_new_idx, _, _) = functions["__aipo_list_new"];
                let (list_len_idx, _, _) = functions["__aipo_list_len"];
                let (list_get_idx, _, _) = functions["__aipo_list_get"];
                let (list_add_idx, _, _) = functions["__aipo_list_add"];
                func.instruction(&Instruction::I32Const(0));
                func.instruction(&Instruction::Call(list_new_idx));
                func.instruction(&Instruction::LocalSet(parts_temp));
                for argument in args {
                    let is_list = matches!(
                        infer_expr_kind(
                            &argument.value,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        ),
                        LocalKind::List(_)
                    );
                    let arg_ty = compile_expr(
                        &argument.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, arg_ty, WasmType::I32);
                    if is_list {
                        func.instruction(&Instruction::LocalSet(elem_temp));
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::LocalSet(idx_temp));
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        func.instruction(&Instruction::Loop(BlockType::Empty));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::LocalGet(elem_temp));
                        func.instruction(&Instruction::Call(list_len_idx));
                        func.instruction(&Instruction::I64GeS);
                        func.instruction(&Instruction::BrIf(1));
                        func.instruction(&Instruction::LocalGet(parts_temp));
                        func.instruction(&Instruction::LocalGet(elem_temp));
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::Call(list_get_idx));
                        func.instruction(&Instruction::Call(list_add_idx));
                        func.instruction(&Instruction::Drop);
                        func.instruction(&Instruction::LocalGet(idx_temp));
                        func.instruction(&Instruction::I64Const(1));
                        func.instruction(&Instruction::I64Add);
                        func.instruction(&Instruction::LocalSet(idx_temp));
                        func.instruction(&Instruction::Br(0));
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::End);
                    } else {
                        func.instruction(&Instruction::LocalSet(elem_temp));
                        func.instruction(&Instruction::LocalGet(parts_temp));
                        func.instruction(&Instruction::LocalGet(elem_temp));
                        func.instruction(&Instruction::I64ExtendI32U);
                        func.instruction(&Instruction::Call(list_add_idx));
                        func.instruction(&Instruction::Drop);
                    }
                }
                func.instruction(&Instruction::LocalGet(parts_temp));
                let (join_idx, _, _) = functions["__aipo_path_join"];
                func.instruction(&Instruction::Call(join_idx));
                return Ok(WasmType::I32);
            }

            // Case 0.46e: `binary.<fn>(...)` module calls.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "binary"
                && !locals.contains_key(mod_name)
            {
                let suffix = method_name
                    .strip_prefix("read_")
                    .or_else(|| method_name.strip_prefix("write_"));
                let known = suffix.is_some_and(|s| {
                    matches!(
                        s,
                        "i8" | "u8"
                            | "i16_le"
                            | "i16_be"
                            | "u16_le"
                            | "u16_be"
                            | "i32_le"
                            | "i32_be"
                            | "u32_le"
                            | "u32_be"
                            | "i64_le"
                            | "i64_be"
                            | "u64_le"
                            | "u64_be"
                            | "f32_le"
                            | "f32_be"
                            | "f64_le"
                            | "f64_be"
                            | "varint"
                    )
                }) || method_name == "slice";
                if !known {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "`binary.{method_name}` is not implemented in the Wasm backend; \
                             use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                let is_write = method_name.starts_with("write_");
                let arity_ok = if method_name == "slice" || is_write {
                    args.len() == 3
                } else {
                    args.len() == 2
                };
                if !arity_ok {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I64Const(0));
                    return Ok(WasmType::I64);
                }
                if statically_not_bytes(&infer_expr_kind(
                    &args[0].value,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) || statically_not_int(&infer_expr_kind(
                    &args[1].value,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                }
                let is_float_op = matches!(suffix, Some("f32_le" | "f32_be" | "f64_le" | "f64_be"));
                if is_write && suffix != Some("varint") {
                    let value_kind =
                        infer_expr_kind(&args[2].value, locals, functions, table_indices, anon_map);
                    let rejects = if is_float_op {
                        statically_not_numeric(&value_kind)
                    } else {
                        statically_not_int(&value_kind)
                    };
                    if rejects {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    }
                }
                let buf_ty = compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, buf_ty, WasmType::I32);
                let off_ty = compile_expr(
                    &args[1].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, off_ty, WasmType::I64);
                if method_name == "slice" {
                    let end_ty = compile_expr(
                        &args[2].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, end_ty, WasmType::I64);
                    let (idx, _, _) = functions["__aipo_binary_slice"];
                    func.instruction(&Instruction::Call(idx));
                    return Ok(WasmType::I32);
                }
                if is_write {
                    let val_ty = compile_expr(
                        &args[2].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(
                        func,
                        val_ty,
                        if is_float_op {
                            WasmType::F64
                        } else {
                            WasmType::I64
                        },
                    );
                }
                let helper = format!("__aipo_binary_{method_name}");
                let (idx, _, _) = functions[&helper];
                func.instruction(&Instruction::Call(idx));
                return Ok(if !is_write && is_float_op {
                    WasmType::F64
                } else if !is_write && method_name == "read_varint" {
                    WasmType::I32
                } else {
                    WasmType::I64
                });
            }

            // Case 0.46f: `random.<fn>(...)` module calls and `Rng` methods.
            //
            // Canon's SplitMix64 state is a (seed, step) pair; the default
            // generator lives in two globals and each `Rng` handle carries its
            // own pair in a dict (see the random helpers).
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "random"
                && !locals.contains_key(mod_name)
            {
                let known = matches!(
                    method_name.as_str(),
                    "create" | "seed" | "int" | "float" | "bool" | "choice" | "shuffle"
                );
                if !known {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "`random.{method_name}` is not implemented in the Wasm backend; \
                             use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                let arity_ok = match method_name.as_str() {
                    "create" => matches!(args.len(), 0 | 1),
                    "seed" | "choice" | "shuffle" => args.len() == 1,
                    "int" => args.len() == 2,
                    _ => args.is_empty(),
                };
                if !arity_ok {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I64Const(0));
                    return Ok(WasmType::I64);
                }
                let mut cx = |func: &mut Function, expr: &HirExpr| {
                    compile_expr(
                        expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )
                };
                let depth = call_depth.min(7);
                let t_i64_a = locals[&format!("__i64_temp_{depth}")].0;
                let t_i64_b = locals[&format!("__i64_temp_{}", (depth + 1).min(7))].0;
                let t_i32 = locals[&format!("__i32_temp_{depth}")].0;
                let elem_ty = |arg: &HirExpr| -> WasmType {
                    match infer_expr_kind(arg, locals, functions, table_indices, anon_map) {
                        LocalKind::List(element) => kind_wasm_type(&element),
                        _ => WasmType::I64,
                    }
                };
                match method_name.as_str() {
                    "create" => {
                        if args.is_empty() {
                            func.instruction(&Instruction::I64Const(0));
                        } else {
                            if statically_not_int(&infer_expr_kind(
                                &args[0].value,
                                locals,
                                functions,
                                table_indices,
                                anon_map,
                            )) {
                                crate::runtime::emit_trap(
                                    func,
                                    crate::runtime::PANIC_TYPE_MISMATCH,
                                );
                            }
                            let ty = cx(func, &args[0].value)?;
                            coerce_type(func, ty, WasmType::I64);
                        }
                        let (idx, _, _) = functions["__aipo_rng_create"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I32);
                    }
                    "seed" => {
                        if statically_not_int(&infer_expr_kind(
                            &args[0].value,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        )) {
                            crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                        }
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I64);
                        func.instruction(&Instruction::GlobalSet(async_helpers.rng_seed));
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::GlobalSet(async_helpers.rng_step));
                        func.instruction(&Instruction::I64Const(0));
                        return Ok(WasmType::I64);
                    }
                    "int" => {
                        for argument in args {
                            if statically_not_int(&infer_expr_kind(
                                &argument.value,
                                locals,
                                functions,
                                table_indices,
                                anon_map,
                            )) {
                                crate::runtime::emit_trap(
                                    func,
                                    crate::runtime::PANIC_TYPE_MISMATCH,
                                );
                            }
                        }
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I64);
                        func.instruction(&Instruction::LocalSet(t_i64_a));
                        let ty = cx(func, &args[1].value)?;
                        coerce_type(func, ty, WasmType::I64);
                        func.instruction(&Instruction::LocalSet(t_i64_b));
                        func.instruction(&Instruction::I32Const(0));
                        let (next_idx, _, _) = functions["__aipo_rng_next_default"];
                        func.instruction(&Instruction::Call(next_idx));
                        func.instruction(&Instruction::LocalGet(t_i64_a));
                        func.instruction(&Instruction::LocalGet(t_i64_b));
                        let (idx, _, _) = functions["__aipo_rng_int"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I64);
                    }
                    "float" | "bool" => {
                        func.instruction(&Instruction::I32Const(0));
                        let (next_idx, _, _) = functions["__aipo_rng_next_default"];
                        func.instruction(&Instruction::Call(next_idx));
                        if method_name == "float" {
                            func.instruction(&Instruction::I64Const(11));
                            func.instruction(&Instruction::I64ShrU);
                            func.instruction(&Instruction::F64ConvertI64U);
                            func.instruction(&Instruction::F64Const(
                                (1.0 / 9_007_199_254_740_992.0).into(),
                            ));
                            func.instruction(&Instruction::F64Mul);
                            return Ok(WasmType::F64);
                        }
                        func.instruction(&Instruction::I64Const(1));
                        func.instruction(&Instruction::I64And);
                        func.instruction(&Instruction::I32WrapI64);
                        return Ok(WasmType::I32);
                    }
                    "choice" => {
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I32);
                        func.instruction(&Instruction::LocalSet(t_i32));
                        func.instruction(&Instruction::I32Const(0));
                        let (next_idx, _, _) = functions["__aipo_rng_next_default"];
                        func.instruction(&Instruction::Call(next_idx));
                        func.instruction(&Instruction::LocalGet(t_i32));
                        let (idx, _, _) = functions["__aipo_rng_choice"];
                        func.instruction(&Instruction::Call(idx));
                        let result_ty = elem_ty(&args[0].value);
                        match result_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64ReinterpretI64);
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32WrapI64);
                            }
                            _ => {}
                        }
                        return Ok(result_ty);
                    }
                    _ => {
                        // shuffle
                        func.instruction(&Instruction::I32Const(0));
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I32);
                        let (idx, _, _) = functions["__aipo_rng_shuffle_default"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I32);
                    }
                }
            }
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && matches!(
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                    LocalKind::Struct(name) if name == "Rng"
                )
                && matches!(
                    method_name.as_str(),
                    "int" | "float" | "bool" | "choice" | "shuffle"
                )
            {
                let arity_ok = match method_name.as_str() {
                    "int" => args.len() == 2,
                    "choice" | "shuffle" => args.len() == 1,
                    _ => args.is_empty(),
                };
                if !arity_ok {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I64Const(0));
                    return Ok(WasmType::I64);
                }
                let depth = call_depth.min(7);
                let dict_temp = locals[&format!("__i32_temp_{depth}")].0;
                let t_i64_a = locals[&format!("__i64_temp_{depth}")].0;
                let t_i64_b = locals[&format!("__i64_temp_{}", (depth + 1).min(7))].0;
                let list_temp = locals[&format!("__i32_temp_{}", (depth + 1).min(7))].0;
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                func.instruction(&Instruction::LocalSet(dict_temp));
                let mut cx = |func: &mut Function, expr: &HirExpr| {
                    compile_expr(
                        expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )
                };
                match method_name.as_str() {
                    "int" => {
                        for argument in args {
                            if statically_not_int(&infer_expr_kind(
                                &argument.value,
                                locals,
                                functions,
                                table_indices,
                                anon_map,
                            )) {
                                crate::runtime::emit_trap(
                                    func,
                                    crate::runtime::PANIC_TYPE_MISMATCH,
                                );
                            }
                        }
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I64);
                        func.instruction(&Instruction::LocalSet(t_i64_a));
                        let ty = cx(func, &args[1].value)?;
                        coerce_type(func, ty, WasmType::I64);
                        func.instruction(&Instruction::LocalSet(t_i64_b));
                        func.instruction(&Instruction::LocalGet(dict_temp));
                        let (next_idx, _, _) = functions["__aipo_rng_next"];
                        func.instruction(&Instruction::Call(next_idx));
                        func.instruction(&Instruction::LocalGet(t_i64_a));
                        func.instruction(&Instruction::LocalGet(t_i64_b));
                        let (idx, _, _) = functions["__aipo_rng_int"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I64);
                    }
                    "float" | "bool" => {
                        func.instruction(&Instruction::LocalGet(dict_temp));
                        let (next_idx, _, _) = functions["__aipo_rng_next"];
                        func.instruction(&Instruction::Call(next_idx));
                        if method_name == "float" {
                            func.instruction(&Instruction::I64Const(11));
                            func.instruction(&Instruction::I64ShrU);
                            func.instruction(&Instruction::F64ConvertI64U);
                            func.instruction(&Instruction::F64Const(
                                (1.0 / 9_007_199_254_740_992.0).into(),
                            ));
                            func.instruction(&Instruction::F64Mul);
                            return Ok(WasmType::F64);
                        }
                        func.instruction(&Instruction::I64Const(1));
                        func.instruction(&Instruction::I64And);
                        func.instruction(&Instruction::I32WrapI64);
                        return Ok(WasmType::I32);
                    }
                    "choice" => {
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I32);
                        func.instruction(&Instruction::LocalSet(list_temp));
                        func.instruction(&Instruction::LocalGet(dict_temp));
                        let (next_idx, _, _) = functions["__aipo_rng_next"];
                        func.instruction(&Instruction::Call(next_idx));
                        func.instruction(&Instruction::LocalGet(list_temp));
                        let (idx, _, _) = functions["__aipo_rng_choice"];
                        func.instruction(&Instruction::Call(idx));
                        let result_ty = match infer_expr_kind(
                            &args[0].value,
                            locals,
                            functions,
                            table_indices,
                            anon_map,
                        ) {
                            LocalKind::List(element) => kind_wasm_type(&element),
                            _ => WasmType::I64,
                        };
                        match result_ty {
                            WasmType::F64 => {
                                func.instruction(&Instruction::F64ReinterpretI64);
                            }
                            WasmType::I32 => {
                                func.instruction(&Instruction::I32WrapI64);
                            }
                            _ => {}
                        }
                        return Ok(result_ty);
                    }
                    _ => {
                        func.instruction(&Instruction::LocalGet(dict_temp));
                        let ty = cx(func, &args[0].value)?;
                        coerce_type(func, ty, WasmType::I32);
                        let (idx, _, _) = functions["__aipo_rng_shuffle"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I32);
                    }
                }
            }

            // Case 0.46g: `url.parse(...)`.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "url"
                && !locals.contains_key(mod_name)
            {
                if method_name != "parse" {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!(
                            "`url.{method_name}` is not implemented in the Wasm backend; \
                             use --engine=vm"
                        ),
                        span: *span,
                    });
                }
                if args.len() != 1 {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                if statically_not_string(&infer_expr_kind(
                    &args[0].value,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                }
                let arg_ty = compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, arg_ty, WasmType::I32);
                let (idx, _, _) = functions["__aipo_url_parse"];
                func.instruction(&Instruction::Call(idx));
                return Ok(WasmType::I32);
            }

            // Case 0.46h: `json.stringify(...)`.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "json"
                && !locals.contains_key(mod_name)
                && method_name == "stringify"
            {
                if !matches!(args.len(), 1 | 2) {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                if args.len() == 2
                    && statically_not_bool(&infer_expr_kind(
                        &args[1].value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    ))
                {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                }
                fn unwrap_cell_kind(kind: &LocalKind) -> &LocalKind {
                    match kind {
                        LocalKind::Cell(_, inner) => unwrap_cell_kind(inner),
                        other => other,
                    }
                }
                let arg_kind =
                    infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                let kind = unwrap_cell_kind(&arg_kind).clone();
                if matches!(kind, LocalKind::Struct(_) | LocalKind::Unknown) {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "`json.stringify` of this value kind is not implemented; \
                                 use --engine=vm"
                            .into(),
                        span: *span,
                    });
                }
                let depth = call_depth.min(7);
                if matches!(kind, LocalKind::Json) {
                    let arg_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, arg_ty, WasmType::I32);
                    if args.len() == 2 {
                        let pretty_ty = compile_expr(
                            &args[1].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, pretty_ty, WasmType::I32);
                    } else {
                        func.instruction(&Instruction::I32Const(0));
                    }
                    func.instruction(&Instruction::I32Const(0));
                    let (idx, _, _) = functions["__aipo_json_stringify"];
                    func.instruction(&Instruction::Call(idx));
                    return Ok(WasmType::I32);
                }
                // Regular value: convert to a node tree (with the active-set
                // cycle guard), then serialize. The pretty argument compiles
                // after the conversion, matching canon's evaluation order.
                let set_local = async_helpers.json_active_set;
                let depth_local = async_helpers.json_active_depth;
                let node_temp = locals[&format!("__i32_temp_{depth}")].0;
                let pretty_temp = locals[&format!("__i32_temp_{}", (depth + 1).min(7))].0;
                func.instruction(&Instruction::I32Const(2048));
                func.instruction(&Instruction::Call(alloc_func_idx));
                func.instruction(&Instruction::GlobalSet(set_local));
                func.instruction(&Instruction::I64Const(0));
                func.instruction(&Instruction::GlobalSet(depth_local));
                compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                emit_convert_json(
                    func,
                    &kind,
                    false,
                    locals,
                    functions,
                    structs,
                    static_strings,
                    alloc_func_idx,
                    async_helpers.fail_globals,
                    *span,
                    async_helpers.json_none_ptr,
                    set_local,
                    depth_local,
                    0,
                )?;
                func.instruction(&Instruction::LocalSet(node_temp));
                if args.len() == 2 {
                    let pretty_ty = compile_expr(
                        &args[1].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, pretty_ty, WasmType::I32);
                } else {
                    func.instruction(&Instruction::I32Const(0));
                }
                func.instruction(&Instruction::LocalSet(pretty_temp));
                func.instruction(&Instruction::LocalGet(node_temp));
                func.instruction(&Instruction::I32Eqz);
                func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                func.instruction(&Instruction::I32Const(0));
                func.instruction(&Instruction::Else);
                func.instruction(&Instruction::LocalGet(node_temp));
                func.instruction(&Instruction::LocalGet(pretty_temp));
                func.instruction(&Instruction::I32Const(0));
                let (idx, _, _) = functions["__aipo_json_stringify"];
                func.instruction(&Instruction::Call(idx));
                func.instruction(&Instruction::End);
                return Ok(WasmType::I32);
            }

            // Case 0.46h: `json.parse(...)` and `len()` on a Json node.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "json"
                && !locals.contains_key(mod_name)
                && method_name == "parse"
            {
                if args.len() != 1 {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                if statically_not_string(&infer_expr_kind(
                    &args[0].value,
                    locals,
                    functions,
                    table_indices,
                    anon_map,
                )) {
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                }
                let arg_ty = compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, arg_ty, WasmType::I32);
                let (idx, _, _) = functions["__aipo_json_parse"];
                func.instruction(&Instruction::Call(idx));
                return Ok(WasmType::I32);
            }
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && method_name == "len"
                && args.is_empty()
                && matches!(
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                    LocalKind::Json
                )
            {
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                let (idx, _, _) = functions["__aipo_json_len"];
                func.instruction(&Instruction::Call(idx));
                return Ok(WasmType::I64);
            }

            // Case 0.47: `math.<fn>(...)` module calls.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "math"
                && !locals.contains_key(mod_name)
            {
                for argument in args {
                    if statically_not_numeric(&infer_expr_kind(
                        &argument.value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    )) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    }
                }
                let all_int = args.iter().all(|a| {
                    matches!(
                        infer_expr_kind(&a.value, locals, functions, table_indices, anon_map),
                        LocalKind::Int
                    )
                });

                // Generic f64 path for other methods.
                match method_name.as_str() {
                    "abs" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        func.instruction(&Instruction::F64Abs);
                    }
                    "min" => {
                        if args.len() != 2 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let a0 = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a0, WasmType::F64);
                        let a1 = compile_expr(
                            &args[1].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a1, WasmType::F64);
                        func.instruction(&Instruction::F64Min);
                    }
                    "max" => {
                        if args.len() != 2 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let a0 = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a0, WasmType::F64);
                        let a1 = compile_expr(
                            &args[1].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a1, WasmType::F64);
                        func.instruction(&Instruction::F64Max);
                    }
                    "floor" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        func.instruction(&Instruction::F64Floor);
                    }
                    "ceil" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        func.instruction(&Instruction::F64Ceil);
                    }
                    "round" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        let temp = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
                        func.instruction(&Instruction::LocalSet(temp));
                        func.instruction(&Instruction::LocalGet(temp));
                        func.instruction(&Instruction::F64Const(0.0.into()));
                        func.instruction(&Instruction::F64Ge);
                        func.instruction(&Instruction::If(BlockType::Result(ValType::F64)));
                        func.instruction(&Instruction::LocalGet(temp));
                        func.instruction(&Instruction::F64Const(0.5.into()));
                        func.instruction(&Instruction::F64Add);
                        func.instruction(&Instruction::F64Floor);
                        func.instruction(&Instruction::Else);
                        func.instruction(&Instruction::LocalGet(temp));
                        func.instruction(&Instruction::F64Const(0.5.into()));
                        func.instruction(&Instruction::F64Sub);
                        func.instruction(&Instruction::F64Ceil);
                        func.instruction(&Instruction::End);
                    }
                    "truncate" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        func.instruction(&Instruction::F64Trunc);
                    }
                    "sqrt" => {
                        if args.len() != 1 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let at = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, at, WasmType::F64);
                        // Canon answers a recoverable failure for a negative input;
                        // IEEE `sqrt` would answer `NaN`.
                        let sqrt_value = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
                        func.instruction(&Instruction::LocalSet(sqrt_value));
                        func.instruction(&Instruction::LocalGet(sqrt_value));
                        func.instruction(&Instruction::F64Const(0.0.into()));
                        func.instruction(&Instruction::F64Lt);
                        func.instruction(&Instruction::If(BlockType::Empty));
                        func.instruction(&Instruction::I32Const(
                            static_strings
                                .get(SQRT_NEGATIVE_MESSAGE)
                                .copied()
                                .unwrap_or_default(),
                        ));
                        func.instruction(&Instruction::GlobalSet(
                            async_helpers.fail_globals.message_idx,
                        ));
                        func.instruction(&Instruction::I32Const(1));
                        func.instruction(&Instruction::GlobalSet(
                            async_helpers.fail_globals.status_idx,
                        ));
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::LocalGet(sqrt_value));
                        func.instruction(&Instruction::F64Sqrt);
                    }
                    "clamp" => {
                        if args.len() != 3 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        let a0 = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a0, WasmType::F64);
                        let a1 = compile_expr(
                            &args[1].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a1, WasmType::F64);
                        let a2 = compile_expr(
                            &args[2].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, a2, WasmType::F64);
                        // Canon treats inverted bounds as a value outside a range: a
                        // recoverable failure, so `or_else` can supply a fallback. The
                        // clamp itself is still min-then-max, which is harmless once the
                        // failure flag is set.
                        let clamp_value = locals[&format!("__f64_temp_{}", call_depth.min(7))].0;
                        let clamp_low =
                            locals[&format!("__f64_temp_{}", (call_depth + 1).min(7))].0;
                        let clamp_high =
                            locals[&format!("__f64_temp_{}", (call_depth + 2).min(7))].0;
                        func.instruction(&Instruction::LocalSet(clamp_high));
                        func.instruction(&Instruction::LocalSet(clamp_low));
                        func.instruction(&Instruction::LocalSet(clamp_value));
                        func.instruction(&Instruction::LocalGet(clamp_low));
                        func.instruction(&Instruction::LocalGet(clamp_high));
                        func.instruction(&Instruction::F64Gt);
                        func.instruction(&Instruction::If(BlockType::Empty));
                        // Canon names both bounds (`... inverted: 3 > 0`), so the
                        // message is assembled here rather than interned whole.
                        let (concat_idx, _, _) = functions["__aipo_str_concat"];
                        let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                        let (float_to_str_idx, _, _) = functions["__aipo_float_to_str"];
                        let msg_temp = locals[&format!("__i32_temp_{}", call_depth.min(7))].0;
                        func.instruction(&Instruction::I32Const(
                            static_strings
                                .get("math.clamp bounds are inverted: ")
                                .copied()
                                .unwrap_or_default(),
                        ));
                        emit_clamp_bound_str(func, clamp_low, int_to_str_idx, float_to_str_idx);
                        func.instruction(&Instruction::Call(concat_idx));
                        func.instruction(&Instruction::LocalSet(msg_temp));
                        func.instruction(&Instruction::LocalGet(msg_temp));
                        func.instruction(&Instruction::I32Const(
                            static_strings.get(" > ").copied().unwrap_or_default(),
                        ));
                        func.instruction(&Instruction::Call(concat_idx));
                        func.instruction(&Instruction::LocalSet(msg_temp));
                        func.instruction(&Instruction::LocalGet(msg_temp));
                        emit_clamp_bound_str(func, clamp_high, int_to_str_idx, float_to_str_idx);
                        func.instruction(&Instruction::Call(concat_idx));
                        func.instruction(&Instruction::LocalSet(msg_temp));
                        func.instruction(&Instruction::LocalGet(msg_temp));
                        func.instruction(&Instruction::GlobalSet(
                            async_helpers.fail_globals.message_idx,
                        ));
                        func.instruction(&Instruction::I32Const(1));
                        func.instruction(&Instruction::GlobalSet(
                            async_helpers.fail_globals.status_idx,
                        ));
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::LocalGet(clamp_value));
                        func.instruction(&Instruction::LocalGet(clamp_low));
                        func.instruction(&Instruction::F64Max);
                        func.instruction(&Instruction::LocalGet(clamp_high));
                        func.instruction(&Instruction::F64Min);
                    }
                    "pow" => {
                        if args.len() != 2 {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "bad arity".into(),
                                span: *span,
                            });
                        }
                        if all_int {
                            // Integer exponentiation by squaring on `i64` scratch
                            // locals. `math.pow(2, 10)` is an integer expression in
                            // canon, so it must stay exact instead of round-tripping
                            // through `f64`.
                            let bty = compile_expr(
                                &args[0].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, bty, WasmType::I64);
                            let base_temp =
                                locals[&format!("__i64_temp_{}", (call_depth + 1).min(7))].0;
                            func.instruction(&Instruction::LocalSet(base_temp));
                            let ety = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, ety, WasmType::I64);
                            let exp_temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                            func.instruction(&Instruction::LocalSet(exp_temp));
                            let res_temp =
                                locals[&format!("__i64_temp_{}", (call_depth + 2).min(7))].0;
                            func.instruction(&Instruction::I64Const(1));
                            func.instruction(&Instruction::LocalSet(res_temp));

                            // A negative exponent has no exact integer result.
                            func.instruction(&Instruction::LocalGet(exp_temp));
                            func.instruction(&Instruction::I64Const(0));
                            func.instruction(&Instruction::I64LtS);
                            func.instruction(&Instruction::If(BlockType::Empty));
                            func.instruction(&Instruction::I64Const(0));
                            func.instruction(&Instruction::LocalSet(res_temp));
                            func.instruction(&Instruction::Else);
                            // while exp > 0 { if exp & 1 { res *= base } base *= base; exp >>= 1 }
                            func.instruction(&Instruction::Block(BlockType::Empty));
                            func.instruction(&Instruction::Loop(BlockType::Empty));
                            func.instruction(&Instruction::LocalGet(exp_temp));
                            func.instruction(&Instruction::I64Eqz);
                            func.instruction(&Instruction::BrIf(1));

                            func.instruction(&Instruction::LocalGet(exp_temp));
                            func.instruction(&Instruction::I64Const(1));
                            func.instruction(&Instruction::I64And);
                            // `i64.and` yields `i64`, but a Wasm `if` needs an `i32`
                            // condition; comparing against zero narrows it.
                            func.instruction(&Instruction::I64Const(0));
                            func.instruction(&Instruction::I64Ne);
                            func.instruction(&Instruction::If(BlockType::Empty));
                            func.instruction(&Instruction::LocalGet(res_temp));
                            func.instruction(&Instruction::LocalGet(base_temp));
                            func.instruction(&Instruction::I64Mul);
                            func.instruction(&Instruction::LocalSet(res_temp));
                            func.instruction(&Instruction::End);

                            func.instruction(&Instruction::LocalGet(base_temp));
                            func.instruction(&Instruction::LocalGet(base_temp));
                            func.instruction(&Instruction::I64Mul);
                            func.instruction(&Instruction::LocalSet(base_temp));

                            func.instruction(&Instruction::LocalGet(exp_temp));
                            func.instruction(&Instruction::I64Const(1));
                            func.instruction(&Instruction::I64ShrU);
                            func.instruction(&Instruction::LocalSet(exp_temp));
                            func.instruction(&Instruction::Br(0));
                            func.instruction(&Instruction::End);
                            func.instruction(&Instruction::End);
                            func.instruction(&Instruction::End);

                            func.instruction(&Instruction::LocalGet(res_temp));
                        } else {
                            let _a0 = compile_expr(
                                &args[0].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            let _a1 = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: "`math.pow` with a non-integer operand is not implemented in the Wasm backend; use --engine=vm".into(),
                                span: *span,
                            });
                        }
                    }
                    _ => {
                        for a in args {
                            let _ = compile_expr(
                                &a.value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                        }
                        func.instruction(&Instruction::F64Const(0.0.into()));
                    }
                }

                // Convert back to int for int-preserving ops. `floor`, `ceil`,
                // `round` and `truncate` answer an Int whatever the argument was; the
                // others keep `Int` only when every operand already was one.
                let always_int = matches!(
                    method_name.as_str(),
                    "floor" | "ceil" | "round" | "truncate"
                );
                let int_preserving = always_int
                    || (all_int && matches!(method_name.as_str(), "abs" | "min" | "max" | "clamp"));
                if method_name == "pow" && all_int {
                    // already i64
                } else if int_preserving {
                    func.instruction(&Instruction::I64TruncF64S);
                }

                if method_name == "pow" && all_int {
                    return Ok(WasmType::I64);
                }
                return Ok(if int_preserving {
                    WasmType::I64
                } else {
                    WasmType::F64
                });
            }

            // pow handled separately below? We returned error above; remove pow from this path by handling before.
            // Case 0.455: `string.slice(text, start, end)` walks code points and
            // clamps its bounds, exactly like an indexing slice does.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "string"
                && !locals.contains_key(mod_name)
                && method_name == "slice"
                && args.len() == 3
            {
                let (str_slice_idx, _, _) = functions["__aipo_str_slice"];
                let text_ty = compile_expr(
                    &args[0].value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, text_ty, WasmType::I32);
                for arg in &args[1..] {
                    // A bound is an `i64` in canon; the helper walks with `i32`
                    // indices, so the value saturates instead of wrapping.
                    let bound_ty = compile_expr(
                        &arg.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, bound_ty, WasmType::I64);
                    let bound_temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(bound_temp));
                    func.instruction(&Instruction::LocalGet(bound_temp));
                    func.instruction(&Instruction::I64Const(i64::from(i32::MAX)));
                    func.instruction(&Instruction::I64GtS);
                    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                    func.instruction(&Instruction::I32Const(i32::MAX));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(bound_temp));
                    func.instruction(&Instruction::I64Const(i64::from(i32::MIN)));
                    func.instruction(&Instruction::I64LtS);
                    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                    func.instruction(&Instruction::I32Const(i32::MIN));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(bound_temp));
                    func.instruction(&Instruction::I32WrapI64);
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::End);
                }
                func.instruction(&Instruction::Call(str_slice_idx));
                return Ok(WasmType::I32);
            }

            // Case 0.459: `string.trim/upper/lower/find` — the helpers that carry
            // their own implementation rather than the shared approximation below.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "string"
                && !locals.contains_key(mod_name)
            {
                let implemented = matches!(
                    method_name.as_str(),
                    "trim"
                        | "upper"
                        | "lower"
                        | "find"
                        | "len"
                        | "byte_len"
                        | "starts_with"
                        | "ends_with"
                        | "contains"
                        | "reverse"
                        | "capitalize"
                        | "split"
                        | "join"
                        | "replace"
                        | "format"
                );
                if implemented {
                    let arity_ok = match method_name.as_str() {
                        "trim" | "upper" | "lower" | "len" | "byte_len" | "reverse"
                        | "capitalize" => args.len() == 1,
                        "replace" => args.len() == 3,
                        _ => args.len() == 2,
                    };
                    if !arity_ok {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: format!("bad arity for `string.{method_name}`"),
                            span: *span,
                        });
                    }
                    if matches!(
                        method_name.as_str(),
                        "trim" | "upper" | "lower" | "len" | "byte_len" | "reverse" | "capitalize"
                    ) && statically_not_string(&infer_expr_kind(
                        &args[0].value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    )) {
                        crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE_MISMATCH);
                    }
                    let text_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, text_ty, WasmType::I32);
                    match method_name.as_str() {
                        "trim" => {
                            let (idx, _, _) = functions["__aipo_str_trim"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "len" => {
                            let (idx, _, _) = functions["__aipo_str_len"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I64);
                        }
                        "byte_len" => {
                            // The pool header already stores the UTF-8 byte count.
                            func.instruction(&Instruction::I32Load(MemArg {
                                offset: 0,
                                align: 2,
                                memory_index: 0,
                            }));
                            func.instruction(&Instruction::I64ExtendI32U);
                            return Ok(WasmType::I64);
                        }
                        "upper" | "lower" => {
                            let (idx, _, _) = functions["__aipo_str_case"];
                            func.instruction(&Instruction::I32Const(i32::from(
                                method_name == "upper",
                            )));
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "reverse" => {
                            let (idx, _, _) = functions["__aipo_str_reverse"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "split" => {
                            let needle_ty = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, needle_ty, WasmType::I32);
                            let (idx, _, _) = functions["__aipo_str_split"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "join" => {
                            // `string.join(sep, listable)`: the separator is the
                            // receiver position in the module call.
                            let list_ty = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, list_ty, WasmType::I32);
                            let (idx, _, _) = functions["__aipo_str_join"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "format" => {
                            // The dict's value type is statically known, so the
                            // conversion is chosen here rather than in the helper.
                            let format_kind = match infer_expr_kind(
                                &args[1].value,
                                locals,
                                functions,
                                table_indices,
                                anon_map,
                            ) {
                                LocalKind::Dict(_, v) if matches!(*v, LocalKind::String) => 1i32,
                                LocalKind::Dict(_, v) if matches!(*v, LocalKind::Float) => 2i32,
                                LocalKind::Dict(_, v) if matches!(*v, LocalKind::Bool) => 3i32,
                                _ => 0i32,
                            };
                            let values_ty = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, values_ty, WasmType::I32);
                            func.instruction(&Instruction::I32Const(format_kind));
                            let (idx, _, _) = functions["__aipo_str_format"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "replace" => {
                            for position in [1usize, 2] {
                                let arg_ty = compile_expr(
                                    &args[position].value,
                                    func,
                                    locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                coerce_type(func, arg_ty, WasmType::I32);
                            }
                            let (idx, _, _) = functions["__aipo_str_replace"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "capitalize" => {
                            // Fold the head up and the tail down: the canonical
                            // `capitalize` keeps only the first letter capital.
                            let (case_idx, _, _) = functions["__aipo_str_case"];
                            let (slice_idx, _, _) = functions["__aipo_str_slice"];
                            let head_slot = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                            func.instruction(&Instruction::LocalSet(head_slot));
                            // head = upper(first code point)
                            func.instruction(&Instruction::LocalGet(head_slot));
                            func.instruction(&Instruction::I32Const(0));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::Call(slice_idx));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::Call(case_idx));
                            // tail = lower(rest)
                            func.instruction(&Instruction::LocalGet(head_slot));
                            func.instruction(&Instruction::I32Const(1));
                            func.instruction(&Instruction::I32Const(i32::MAX));
                            func.instruction(&Instruction::Call(slice_idx));
                            func.instruction(&Instruction::I32Const(0));
                            func.instruction(&Instruction::Call(case_idx));
                            let (concat_idx, _, _) = functions["__aipo_str_concat"];
                            func.instruction(&Instruction::Call(concat_idx));
                            return Ok(WasmType::I32);
                        }
                        "contains" => {
                            // `contains` is "found somewhere", so a `-1` answer is
                            // the only negative one.
                            let needle_ty = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, needle_ty, WasmType::I32);
                            let (idx, _, _) = functions["__aipo_str_find"];
                            func.instruction(&Instruction::Call(idx));
                            // `find` answers the `none` sentinel when absent; a match
                            // at position 0 is still a match.
                            func.instruction(&Instruction::I64Const(0));
                            func.instruction(&Instruction::I64GeS);
                            return Ok(WasmType::I32);
                        }
                        _ => {
                            let needle_ty = compile_expr(
                                &args[1].value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, needle_ty, WasmType::I32);
                            let name = if method_name == "starts_with" {
                                "__aipo_str_starts"
                            } else if method_name == "ends_with" {
                                "__aipo_str_ends"
                            } else {
                                "__aipo_str_find"
                            };
                            let (idx, _, _) = functions[name];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(if name == "__aipo_str_find" {
                                WasmType::I64
                            } else {
                                WasmType::I32
                            });
                        }
                    }
                }
            }

            // Case 0.46: `string.<fn>(...)` module calls (approximated).
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "string"
                && !locals.contains_key(mod_name)
            {
                // compile all args
                let mut first_str_temp: Option<u32> = None;
                for a in args {
                    let at = compile_expr(
                        &a.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    let kind =
                        infer_expr_kind(&a.value, locals, functions, table_indices, anon_map);
                    if matches!(kind, LocalKind::String) {
                        coerce_type(func, at, WasmType::I32);
                        if first_str_temp.is_none() {
                            let temp = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                            func.instruction(&Instruction::LocalSet(temp));
                            first_str_temp = Some(temp);
                        } else {
                            func.instruction(&Instruction::Drop);
                        }
                    } else if matches!(kind, LocalKind::Int) {
                        coerce_type(func, at, WasmType::I64);
                        func.instruction(&Instruction::Drop);
                    } else if matches!(kind, LocalKind::Bool) {
                        coerce_type(func, at, WasmType::I32);
                        func.instruction(&Instruction::Drop);
                    } else {
                        // default coerce to i32
                        coerce_type(func, at, WasmType::I32);
                        func.instruction(&Instruction::Drop);
                    }
                }
                // Determine return type
                let returns_int = matches!(method_name.as_str(), "len" | "byte_len" | "find");
                let returns_bool = matches!(
                    method_name.as_str(),
                    "contains" | "starts_with" | "ends_with"
                );
                let returns_list = matches!(method_name.as_str(), "split");
                if returns_int {
                    func.instruction(&Instruction::I64Const(0));
                    return Ok(WasmType::I64);
                }
                if returns_bool {
                    func.instruction(&Instruction::I32Const(1));
                    return Ok(WasmType::I32);
                }
                if returns_list {
                    // return empty list
                    let (list_new_idx, _, _) = functions["__aipo_list_new"];
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::Call(list_new_idx));
                    return Ok(WasmType::I32);
                }
                // string-returning: return first string arg if captured
                if let Some(temp) = first_str_temp {
                    func.instruction(&Instruction::LocalGet(temp));
                } else {
                    func.instruction(&Instruction::I32Const(0));
                }
                return Ok(WasmType::I32);
            }

            // Case 0.45: `task.<fn>(...)` module calls (approximated).
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "task"
                && !locals.contains_key(mod_name)
            {
                // Every member below reads its arguments itself; only a call whose
                // arguments have no runtime meaning discards them here.
                let handles_args = matches!(
                    method_name.as_str(),
                    "all" | "race" | "spawn" | "timeout" | "sleep" | "cancel"
                );
                if !handles_args {
                    for a in args {
                        let at = compile_expr(
                            &a.value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        let kind =
                            infer_expr_kind(&a.value, locals, functions, table_indices, anon_map);
                        // A `task.*` argument is only ever consumed by the stub that
                        // drives the call; its representation is irrelevant here, so
                        // every kind collapses onto the same coercion-and-drop.
                        let arg_ty = match kind {
                            LocalKind::Int => WasmType::I64,
                            _ => WasmType::I32,
                        };
                        coerce_type(func, at, arg_ty);
                        func.instruction(&Instruction::Drop);
                    }
                }
                // `task.sleep(n)` advances the virtual clock by `n` ticks and yields
                // nothing observable.
                if method_name == "sleep" && args.len() == 1 {
                    let at = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, at, WasmType::I64);
                    let (sleep_idx, _, _) = functions["__aipo_task_sleep"];
                    func.instruction(&Instruction::Call(sleep_idx));
                    return Ok(WasmType::I64);
                }
                // `task.cancel(t)` marks the task cancelled without waiting for it.
                if method_name == "cancel" && args.len() == 1 {
                    let at = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, at, WasmType::I32);
                    let (cancel_idx, _, _) = functions["__aipo_task_cancel"];
                    func.instruction(&Instruction::Call(cancel_idx));
                    return Ok(WasmType::I64);
                }
                // `task.group()` opens a structured scope: the members spawned on it
                // are kept in a list, which `wait` joins in spawn order.
                if method_name == "group" {
                    let (list_new_idx, _, _) = functions["__aipo_list_new"];
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::Call(list_new_idx));
                    return Ok(WasmType::I32);
                }
                // `task.timeout(task, ticks)` yields the value when the body finishes
                // within the deadline and raises `Failure("timeout")` otherwise. The
                // body's elapsed virtual time is what the deadline is compared to.
                if method_name == "timeout" && args.len() == 2 {
                    let task_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, task_ty, WasmType::I32);
                    let task_slot = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(task_slot));
                    let ticks_ty = compile_expr(
                        &args[1].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, ticks_ty, WasmType::I64);
                    let deadline_slot = locals["__race_ticks"].0;
                    func.instruction(&Instruction::LocalSet(deadline_slot));
                    func.instruction(&Instruction::LocalGet(task_slot));
                    func.instruction(&Instruction::Call(async_helpers.await_idx));
                    let value_slot = locals["__race_best"].0;
                    func.instruction(&Instruction::LocalSet(value_slot));
                    // elapsed > deadline -> raise the failure, keeping the zero the
                    // failure path already yields.
                    func.instruction(&Instruction::LocalGet(task_slot));
                    func.instruction(&Instruction::I64Load(MemArg {
                        offset: 48,
                        align: 3,
                        memory_index: 0,
                    }));
                    func.instruction(&Instruction::LocalGet(deadline_slot));
                    func.instruction(&Instruction::I64GtS);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(
                        static_strings.get("timeout").copied().unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::GlobalSet(
                        async_helpers.fail_globals.message_idx,
                    ));
                    func.instruction(&Instruction::I32Const(1));
                    func.instruction(&Instruction::GlobalSet(
                        async_helpers.fail_globals.status_idx,
                    ));
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::LocalGet(value_slot));
                    return Ok(WasmType::I64);
                }
                if method_name == "race" {
                    // `race` answers the value of the member that finished first, which
                    // the driven body's elapsed virtual time decides.
                    if args.len() == 1 {
                        let (list_len_idx, _, _) = functions["__aipo_list_len"];
                        let (list_get_idx, _, _) = functions["__aipo_list_get"];
                        let tasks_ty = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, tasks_ty, WasmType::I32);
                        let tasks_slot = locals[&format!("__call_temp_{}", call_depth.min(7))].0;
                        func.instruction(&Instruction::LocalSet(tasks_slot));
                        let idx_slot = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                        let len_slot = locals[&format!("__i64_temp_{}", (call_depth + 1).min(7))].0;
                        let best_slot = locals["__race_best"].0;
                        let best_ticks_slot = locals["__race_ticks"].0;
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::LocalSet(idx_slot));
                        func.instruction(&Instruction::I64Const(i64::MAX));
                        func.instruction(&Instruction::LocalSet(best_ticks_slot));
                        func.instruction(&Instruction::I64Const(0));
                        func.instruction(&Instruction::LocalSet(best_slot));
                        func.instruction(&Instruction::LocalGet(tasks_slot));
                        func.instruction(&Instruction::Call(list_len_idx));
                        func.instruction(&Instruction::LocalSet(len_slot));
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        func.instruction(&Instruction::Loop(BlockType::Empty));
                        func.instruction(&Instruction::LocalGet(idx_slot));
                        func.instruction(&Instruction::LocalGet(len_slot));
                        func.instruction(&Instruction::I64GeS);
                        func.instruction(&Instruction::BrIf(1));
                        func.instruction(&Instruction::LocalGet(tasks_slot));
                        func.instruction(&Instruction::LocalGet(idx_slot));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::Call(list_get_idx));
                        func.instruction(&Instruction::I32WrapI64);
                        let member_slot = locals[&format!("__index_value_{}", call_depth.min(7))].0;
                        func.instruction(&Instruction::LocalTee(member_slot));
                        func.instruction(&Instruction::Call(async_helpers.await_idx));
                        func.instruction(&Instruction::LocalSet(locals["__race_value"].0));
                        // The list holds handles; read the member back for its elapsed
                        // time and keep the result of the earliest one.
                        func.instruction(&Instruction::LocalGet(tasks_slot));
                        func.instruction(&Instruction::LocalGet(idx_slot));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::Call(list_get_idx));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::I64Load(MemArg {
                            offset: 48,
                            align: 3,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalSet(locals["__race_elapsed"].0));
                        func.instruction(&Instruction::LocalGet(locals["__race_elapsed"].0));
                        func.instruction(&Instruction::LocalGet(best_ticks_slot));
                        func.instruction(&Instruction::I64LtS);
                        func.instruction(&Instruction::If(BlockType::Empty));
                        func.instruction(&Instruction::LocalGet(locals["__race_value"].0));
                        func.instruction(&Instruction::LocalSet(best_slot));
                        func.instruction(&Instruction::LocalGet(locals["__race_elapsed"].0));
                        func.instruction(&Instruction::LocalSet(best_ticks_slot));
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::LocalGet(idx_slot));
                        func.instruction(&Instruction::I64Const(1));
                        func.instruction(&Instruction::I64Add);
                        func.instruction(&Instruction::LocalSet(idx_slot));
                        func.instruction(&Instruction::Br(0));
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::LocalGet(best_slot));
                        return Ok(WasmType::I64);
                    }
                    return Ok(WasmType::I64);
                }
                if method_name == "all" {
                    // `task.all` drives every task in the argument list in the order it
                    // was given and collects the values, so a List results.
                    let tasks_ty = if args.len() == 1 {
                        let tasks_ty = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, tasks_ty, WasmType::I32);
                        tasks_ty
                    } else {
                        let (list_new_idx, _, _) = functions["__aipo_list_new"];
                        func.instruction(&Instruction::I32Const(0));
                        func.instruction(&Instruction::Call(list_new_idx));
                        WasmType::I32
                    };
                    let tasks_slot = locals["__join_out"].0;
                    // `coerce_type` above may have left the handle as the list it is.
                    let _ = tasks_ty;
                    func.instruction(&Instruction::LocalSet(tasks_slot));
                    emit_task_join_list(
                        func,
                        tasks_slot,
                        locals,
                        functions,
                        async_helpers.await_idx,
                        call_depth,
                    );
                    return Ok(WasmType::I32);
                }
                if method_name == "spawn" {
                    let (create_idx, _, _) = functions["__aipo_task_create"];
                    emit_spawn_task(func, args, table_indices, create_idx);
                    return Ok(WasmType::I32);
                }
                // sleep, cancel, timeout -> i64/none
                func.instruction(&Instruction::I64Const(0));
                return Ok(WasmType::I64);
            }

            // Case 0.44: `time.<fn>(...)` module calls.
            //
            // `time.now()`/`time.monotonic()` read the host clock through two
            // imports. The value is `f64` seconds, which is what `total_seconds()`
            // hands back; a program that never reads the clock imports nothing.
            if let HirExpr::Dot(base, method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "time"
                && !locals.contains_key(mod_name)
            {
                let Some(clock) = async_helpers.host_clock else {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "`time` call in a module compiled without the clock import".into(),
                        span: *span,
                    });
                };
                let import_idx = match method_name.as_str() {
                    "now" => clock.now_idx,
                    "monotonic" => clock.monotonic_idx,
                    other => {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: format!("unknown `time` member `{other}`"),
                            span: *span,
                        });
                    }
                };
                for arg in args {
                    let at = compile_expr(
                        &arg.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    let _ = at;
                    func.instruction(&Instruction::Drop);
                }
                func.instruction(&Instruction::Call(import_idx));
                return Ok(WasmType::F64);
            }

            // Case 0.44b: `time.<fn>(...)` module calls (approximated).
            if let HirExpr::Dot(base, _method_name, _) = &**callee
                && let HirExpr::Identifier(mod_name, _) = &**base
                && mod_name == "time"
                && !locals.contains_key(mod_name)
            {
                for a in args {
                    let at = compile_expr(
                        &a.value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    let kind =
                        infer_expr_kind(&a.value, locals, functions, table_indices, anon_map);
                    if matches!(kind, LocalKind::Int) {
                        coerce_type(func, at, WasmType::I64);
                        func.instruction(&Instruction::Drop);
                    } else {
                        coerce_type(func, at, WasmType::I32);
                        func.instruction(&Instruction::Drop);
                    }
                }
                // now/monotonic return a time value; represent as f64 seconds 0.0
                func.instruction(&Instruction::F64Const(0.0.into()));
                return Ok(WasmType::F64);
            }

            // Case 0.5: Enum tuple variant constructor call: `Enum.Variant(...)`
            if let HirExpr::Dot(receiver, variant_name, _) = &**callee
                && let HirExpr::Identifier(enum_name, _) = &**receiver
            {
                let candidate_variant = format!("{enum_name}.{variant_name}");
                if let Some(layout) = structs.get(&candidate_variant)
                    && let Some(&str_ptr) = static_strings.get(&candidate_variant)
                {
                    let temp_name = format!("__struct_temp_{}", struct_depth.min(7));
                    let struct_temp = locals[&temp_name].0;

                    func.instruction(&Instruction::I32Const(layout.size as i32));
                    func.instruction(&Instruction::Call(alloc_func_idx));
                    func.instruction(&Instruction::LocalSet(struct_temp));

                    func.instruction(&Instruction::LocalGet(struct_temp));
                    func.instruction(&Instruction::I32Const(str_ptr));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: 0,
                        align: 2,
                        memory_index: 0,
                    }));

                    for (i, arg) in args.iter().enumerate() {
                        func.instruction(&Instruction::LocalGet(struct_temp));
                        let arg_ty = compile_expr(
                            &arg.value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth + 1,
                            call_depth,
                        )?;
                        emit_to_abi(func, arg_ty);
                        func.instruction(&Instruction::I64Store(MemArg {
                            offset: (8 + i * 8) as u64,
                            align: 3,
                            memory_index: 0,
                        }));
                    }

                    func.instruction(&Instruction::LocalGet(struct_temp));
                    return Ok(WasmType::I32);
                }
            }

            // Case 0.7: Zero-arg method call that binds a member the property path
            // already resolves.
            //
            // In Aipo `l.len()` binds the same `len` member the property path
            // resolves, so compiling the callee as a property and then emitting
            // `call_indirect` on the length would invoke garbage (or recurse
            // into table entry 0 for an empty list). `time.now()` is an `f64`
            // already, so `total_seconds()` is that same value. Compile both as
            // the property; a struct receiver keeps its own method.
            if let HirExpr::Dot(receiver, method_name, dot_span) = &**callee
                && args.is_empty()
            {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                let is_member = method_name == "len"
                    && matches!(
                        receiver_kind,
                        LocalKind::List(_)
                            | LocalKind::Dict(..)
                            | LocalKind::Range
                            | LocalKind::String
                            | LocalKind::Bytes
                    );
                let is_clock = method_name == "total_seconds"
                    && !matches!(receiver_kind, LocalKind::Struct(_) | LocalKind::Fn(_));
                if is_member || is_clock {
                    let prop = HirExpr::Dot(receiver.clone(), method_name.clone(), *dot_span);
                    return compile_expr(
                        &prop,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    );
                }
            }

            // Case 0.79: receive-form method calls.
            //
            // `String.encode()` / `encode_utf8()` answer a fresh `Bytes` buffer.
            // Canon registers them as receiver methods only (`string.encode(s)` is
            // an unknown member), so the module-form rewrite below cannot carry
            // them.
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && matches!(method_name.as_str(), "encode" | "encode_utf8")
                && args.is_empty()
                && matches!(
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                    LocalKind::String
                )
            {
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                // A `String` is immutable and a `Bytes` is not, so the payload is
                // copied rather than shared.
                func.instruction(&Instruction::I32Const(0));
                func.instruction(&Instruction::I32Const(i32::MAX));
                let (slice_idx, _, _) = functions["__aipo_bytes_slice"];
                func.instruction(&Instruction::Call(slice_idx));
                return Ok(WasmType::I32);
            }

            // Canon spells a module operation both ways (`string.split(s, ",")`
            // and `s.split(",")`). Everything below implements the module form, so
            // a receiver call is rewritten to it before dispatch: the receiver
            // becomes the first argument and the module name comes from the
            // receiver's kind. Without this, `"a,b".split(",")` fell through to
            // "unknown field on struct".
            if let HirExpr::Dot(receiver, method_name, method_span) = &**callee {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                let module_name = match &receiver_kind {
                    LocalKind::String => Some("string"),
                    _ => None,
                };
                if let Some(module) = module_name
                    && !locals.contains_key(module)
                    && matches!(
                        method_name.as_str(),
                        "trim"
                            | "upper"
                            | "lower"
                            | "find"
                            | "len"
                            | "byte_len"
                            | "starts_with"
                            | "ends_with"
                            | "contains"
                            | "reverse"
                            | "capitalize"
                            | "split"
                            | "join"
                            | "replace"
                            | "format"
                    )
                {
                    let rewritten_callee = HirExpr::Dot(
                        Box::new(HirExpr::Identifier(module.to_string(), *method_span)),
                        method_name.clone(),
                        *method_span,
                    );
                    let mut rewritten_args = Vec::with_capacity(args.len() + 1);
                    rewritten_args.push(aipo_hir::HirCallArg {
                        name: None,
                        value: (**receiver).clone(),
                        span: *method_span,
                    });
                    rewritten_args.extend(args.iter().cloned());
                    let rewritten =
                        HirExpr::Call(Box::new(rewritten_callee), rewritten_args, *span);
                    return compile_expr(
                        &rewritten,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    );
                }
            }

            // Case 0.75: `group.spawn(...)` / `group.wait()` on a `task.group()`.
            //
            // A group is the list of the tasks spawned on it: `spawn` appends a new
            // task handle and `wait` joins every member in spawn order.
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && matches!(method_name.as_str(), "spawn" | "wait")
                && matches!(
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                    LocalKind::List(_)
                )
            {
                let list_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, list_ty, WasmType::I32);
                let group_slot = locals["__join_out"].0;
                func.instruction(&Instruction::LocalSet(group_slot));
                if method_name == "spawn" {
                    let (list_add_idx, _, _) = functions["__aipo_list_add"];
                    let (create_idx, _, _) = functions["__aipo_task_create"];
                    func.instruction(&Instruction::LocalGet(group_slot));
                    emit_spawn_task(func, args, table_indices, create_idx);
                    // The list stores every element as `i64`.
                    func.instruction(&Instruction::I64ExtendI32U);
                    func.instruction(&Instruction::Call(list_add_idx));
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::I32Const(0));
                    return Ok(WasmType::I32);
                }
                emit_task_join_list(
                    func,
                    group_slot,
                    locals,
                    functions,
                    async_helpers.await_idx,
                    call_depth,
                );
                return Ok(WasmType::I32);
            }

            // Case 0.8: List `.add(...)` dynamic append
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && method_name == "add"
                && args.len() == 1
            {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                let is_struct_method = match &receiver_kind {
                    LocalKind::Struct(s) => functions.contains_key(&format!("{s}.add")),
                    _ => false,
                };
                if !is_struct_method {
                    let (list_add_idx, _, _) = functions["__aipo_list_add"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let val_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_to_abi(func, val_ty);
                    func.instruction(&Instruction::Call(list_add_idx));
                    return Ok(WasmType::I64);
                }
            }

            // Case 0.81: List and collection predicates/accessors.
            if let HirExpr::Dot(receiver, method_name, _) = &**callee {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                if method_name == "is_empty"
                    && args.is_empty()
                    && matches!(
                        receiver_kind,
                        LocalKind::List(_)
                            | LocalKind::Dict(..)
                            | LocalKind::Range
                            | LocalKind::String
                            | LocalKind::Bytes
                    )
                {
                    let len_prop = HirExpr::Dot(receiver.clone(), "len".to_string(), *span);
                    let zero = HirExpr::Literal(Literal::Int("0".to_string()), *span);
                    let cmp =
                        HirExpr::Binary(BinaryOp::Equal, Box::new(len_prop), Box::new(zero), *span);
                    return compile_expr(
                        &cmp,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    );
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && (method_name == "first" || method_name == "last")
                    && args.is_empty()
                {
                    let (list_get_idx, _, _) = functions["__aipo_list_get"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    if method_name == "first" {
                        func.instruction(&Instruction::I32Const(0));
                    } else {
                        let temp = locals["__dot_temp"].0;
                        func.instruction(&Instruction::LocalSet(temp));
                        func.instruction(&Instruction::LocalGet(temp));
                        func.instruction(&Instruction::LocalGet(temp));
                        let (list_len_idx, _, _) = functions["__aipo_list_len"];
                        func.instruction(&Instruction::Call(list_len_idx));
                        func.instruction(&Instruction::I32WrapI64);
                        func.instruction(&Instruction::I32Const(1));
                        func.instruction(&Instruction::I32Sub);
                    }
                    func.instruction(&Instruction::Call(list_get_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "contains"
                    && args.len() == 1
                {
                    let (list_contains_idx, _, _) = functions["__aipo_list_contains"];
                    let elem_kind = match &receiver_kind {
                        LocalKind::List(element) => (**element).clone(),
                        _ => LocalKind::Unknown,
                    };
                    let elem_tag = comparable_kind_tag(&elem_kind);
                    let value_tag = comparable_kind_tag(&infer_expr_kind(
                        &args[0].value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    ));
                    let (Some(elem_tag), Some(value_tag)) = (elem_tag, value_tag) else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "Wasm cannot prove the element kind of `contains`; \
                                      use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    };
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let val_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_to_abi(func, val_ty);
                    func.instruction(&Instruction::I32Const(elem_tag));
                    func.instruction(&Instruction::I32Const(value_tag));
                    func.instruction(&Instruction::Call(list_contains_idx));
                    return Ok(WasmType::I32);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "insert"
                    && args.len() == 2
                {
                    let (list_insert_idx, _, _) = functions["__aipo_list_insert"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let idx_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, idx_ty, WasmType::I32);
                    let val_ty = compile_expr(
                        &args[1].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_to_abi(func, val_ty);
                    func.instruction(&Instruction::Call(list_insert_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "remove_last"
                    && args.is_empty()
                {
                    let (list_remove_last_idx, _, _) = functions["__aipo_list_remove_last"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_remove_last_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "remove_at"
                    && args.len() == 1
                {
                    let (list_remove_at_idx, _, _) = functions["__aipo_list_remove_at"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let idx_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, idx_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_remove_at_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "remove"
                    && args.len() == 1
                {
                    let (list_remove_idx, _, _) = functions["__aipo_list_remove"];
                    let elem_kind = match &receiver_kind {
                        LocalKind::List(element) => (**element).clone(),
                        _ => LocalKind::Unknown,
                    };
                    let elem_tag = comparable_kind_tag(&elem_kind);
                    let value_tag = comparable_kind_tag(&infer_expr_kind(
                        &args[0].value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    ));
                    let (Some(elem_tag), Some(value_tag)) = (elem_tag, value_tag) else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "Wasm cannot prove the element kind of `remove`; \
                                      use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    };
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let val_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_to_abi(func, val_ty);
                    func.instruction(&Instruction::I32Const(elem_tag));
                    func.instruction(&Instruction::I32Const(value_tag));
                    func.instruction(&Instruction::Call(list_remove_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "clear"
                    && args.is_empty()
                {
                    let (list_clear_idx, _, _) = functions["__aipo_list_clear"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_clear_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && (method_name == "count" || method_name == "find")
                    && args.len() == 1
                {
                    let helper_idx = if method_name == "count" {
                        functions["__aipo_list_count"].0
                    } else {
                        functions["__aipo_list_find"].0
                    };
                    let elem_kind = match &receiver_kind {
                        LocalKind::List(element) => (**element).clone(),
                        _ => LocalKind::Unknown,
                    };
                    let elem_tag = comparable_kind_tag(&elem_kind);
                    let value_tag = comparable_kind_tag(&infer_expr_kind(
                        &args[0].value,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                    ));
                    let (Some(elem_tag), Some(value_tag)) = (elem_tag, value_tag) else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "Wasm cannot prove the element kind of `count`/`find`; \
                                      use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    };
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let val_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    emit_to_abi(func, val_ty);
                    func.instruction(&Instruction::I32Const(elem_tag));
                    func.instruction(&Instruction::I32Const(value_tag));
                    func.instruction(&Instruction::Call(helper_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "reverse"
                    && args.is_empty()
                {
                    let (list_reverse_idx, _, _) = functions["__aipo_list_reverse"];
                    let (list_slice_idx, _, _) = functions["__aipo_list_slice"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::I32Const(i32::MAX));
                    func.instruction(&Instruction::Call(list_slice_idx));
                    func.instruction(&Instruction::Call(list_reverse_idx));
                    return Ok(WasmType::I32);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && (method_name == "transform" || method_name == "map")
                    && args.len() == 1
                {
                    let (list_transform_idx, _, _) = functions["__aipo_list_transform"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let cb_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, cb_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_transform_idx));
                    return Ok(WasmType::I32);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "filter"
                    && args.len() == 1
                {
                    let (list_filter_idx, _, _) = functions["__aipo_list_filter"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    let cb_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, cb_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_filter_idx));
                    return Ok(WasmType::I32);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "sort"
                    && args.is_empty()
                {
                    let (list_sort_idx, _, _) = functions["__aipo_list_sort"];
                    let (list_slice_idx, _, _) = functions["__aipo_list_slice"];
                    let elem_kind = match &receiver_kind {
                        LocalKind::List(element) => (**element).clone(),
                        _ => LocalKind::Unknown,
                    };
                    let Some(elem_tag) = comparable_kind_tag(&elem_kind) else {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "Wasm cannot prove the element kind of `list.sort`; \
                                      use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    };
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    // Canon's `sort` yields a new ordered list and leaves the receiver
                    // as it was, so sorting happens on a window over the whole list.
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::I32Const(i32::MAX));
                    func.instruction(&Instruction::Call(list_slice_idx));
                    func.instruction(&Instruction::I32Const(elem_tag));
                    func.instruction(&Instruction::Call(list_sort_idx));
                    return Ok(WasmType::I32);
                }
                if matches!(receiver_kind, LocalKind::List(_))
                    && method_name == "sort_by"
                    && args.len() == 1
                {
                    let (list_sort_by_idx, _, _) = functions["__aipo_list_sort_by"];
                    let (list_slice_idx, _, _) = functions["__aipo_list_slice"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::I32Const(i32::MAX));
                    func.instruction(&Instruction::Call(list_slice_idx));
                    let cb_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, cb_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_sort_by_idx));
                    return Ok(WasmType::I32);
                }
            }

            // Case 0.82: Dict `.has(...)` key presence check
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && method_name == "has"
                && args.len() == 1
            {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                if matches!(receiver_kind, LocalKind::Dict(..)) {
                    let (dict_has_idx, _, _) = functions["__aipo_dict_has"];
                    let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);

                    let key_expr = &args[0].value;
                    let key_kind =
                        infer_expr_kind(key_expr, locals, functions, table_indices, anon_map);
                    let k_ty = compile_expr(
                        key_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    if matches!(key_kind, LocalKind::String) {
                        coerce_type(func, k_ty, WasmType::I32);
                        func.instruction(&Instruction::Call(string_hash_idx));
                    } else {
                        coerce_type(func, k_ty, WasmType::I64);
                    }
                    func.instruction(&Instruction::Call(dict_has_idx));
                    return Ok(WasmType::I32);
                }
            }

            // Case 0.82b: Dict `.get(...)`
            //
            // Canon returns the value or `none`. The value kind picks the
            // sentinel the absent case answers: `i64::MIN` for Int, a quiet
            // NaN pattern for Float, 2 for Bool, and the null pointer for
            // handles, so a stored zero stays tellable from a missing key.
            // An unknown value kind has no sentinel to pick, so it stays a
            // declared refusal.
            if let HirExpr::Dot(receiver, method_name, _) = &**callee
                && method_name == "get"
                && args.len() == 1
            {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                if let LocalKind::Dict(key_kind0, value_kind0) = &receiver_kind {
                    fn unwrap_kind(kind: &LocalKind) -> LocalKind {
                        match kind {
                            LocalKind::Nullable(inner) | LocalKind::Cell(_, inner) => {
                                unwrap_kind(inner)
                            }
                            other => other.clone(),
                        }
                    }
                    let value_kind = unwrap_kind(value_kind0);
                    if matches!(value_kind, LocalKind::Unknown) {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "`dict.get` on a dictionary of unknown value kind; \
                                     use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    }
                    let (lookup_idx, _, _) = functions["__aipo_dict_lookup"];
                    let (has_idx, _, _) = functions["__aipo_dict_has"];
                    let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                    let depth = call_depth.min(7);
                    let dict_temp = locals[&format!("__i32_temp_{depth}")].0;
                    let key_temp = locals[&format!("__i64_temp_{depth}")].0;

                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::LocalSet(dict_temp));

                    let key_expr = &args[0].value;
                    let key_kind =
                        infer_expr_kind(key_expr, locals, functions, table_indices, anon_map);
                    let k_ty = compile_expr(
                        key_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    if matches!(unwrap_kind(&key_kind), LocalKind::String)
                        || matches!(unwrap_kind(key_kind0), LocalKind::String)
                    {
                        coerce_type(func, k_ty, WasmType::I32);
                        func.instruction(&Instruction::Call(string_hash_idx));
                    } else {
                        coerce_type(func, k_ty, WasmType::I64);
                    }
                    func.instruction(&Instruction::LocalSet(key_temp));

                    let result_ty: WasmType = kind_wasm_type(&value_kind);
                    func.instruction(&Instruction::LocalGet(dict_temp));
                    func.instruction(&Instruction::LocalGet(key_temp));
                    func.instruction(&Instruction::Call(has_idx));
                    func.instruction(&Instruction::If(BlockType::Result(match result_ty {
                        WasmType::I32 => ValType::I32,
                        WasmType::F64 => ValType::F64,
                        _ => ValType::I64,
                    })));
                    func.instruction(&Instruction::LocalGet(dict_temp));
                    func.instruction(&Instruction::LocalGet(key_temp));
                    func.instruction(&Instruction::Call(lookup_idx));
                    match result_ty {
                        WasmType::F64 => {
                            func.instruction(&Instruction::F64ReinterpretI64);
                        }
                        WasmType::I32 => {
                            func.instruction(&Instruction::I32WrapI64);
                        }
                        _ => {}
                    }
                    func.instruction(&Instruction::Else);
                    match value_kind {
                        LocalKind::Float => {
                            func.instruction(&Instruction::I64Const(
                                crate::runtime::FLOAT_NONE_BITS,
                            ));
                            func.instruction(&Instruction::F64ReinterpretI64);
                        }
                        LocalKind::Bool => {
                            func.instruction(&Instruction::I32Const(2));
                        }
                        LocalKind::Int => {
                            func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                        }
                        _ if result_ty == WasmType::I32 => {
                            func.instruction(&Instruction::I32Const(0));
                        }
                        _ => {
                            func.instruction(&Instruction::I64Const(crate::runtime::NONE_I64));
                        }
                    }
                    func.instruction(&Instruction::End);
                    return Ok(result_ty);
                }
            }

            // Case 0.83: Dict `.is_empty()`, `.remove(key)`, `.keys()`, `.values()`
            if let HirExpr::Dot(receiver, method_name, _) = &**callee {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                if matches!(receiver_kind, LocalKind::Dict(..))
                    && matches!(
                        method_name.as_str(),
                        "is_empty" | "remove" | "keys" | "values"
                    )
                {
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);

                    match method_name.as_str() {
                        "is_empty" => {
                            let (idx, _, _) = functions["__aipo_dict_is_empty"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "remove" => {
                            let (idx, _, _) = functions["__aipo_dict_remove"];
                            let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                            let key_expr = &args[0].value;
                            let key_kind = infer_expr_kind(
                                key_expr,
                                locals,
                                functions,
                                table_indices,
                                anon_map,
                            );
                            let k_ty = compile_expr(
                                key_expr,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            if matches!(key_kind, LocalKind::String) {
                                coerce_type(func, k_ty, WasmType::I32);
                                func.instruction(&Instruction::Call(string_hash_idx));
                            } else {
                                coerce_type(func, k_ty, WasmType::I64);
                            }
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I64);
                        }
                        "keys" => {
                            let (idx, _, _) = functions["__aipo_dict_keys"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        "values" => {
                            let (idx, _, _) = functions["__aipo_dict_values"];
                            func.instruction(&Instruction::Call(idx));
                            return Ok(WasmType::I32);
                        }
                        other => {
                            return Err(WasmCompileError::UnsupportedExpr {
                                message: format!(
                                    "dictionary method `{other}` reached a dispatch arm that does not handle it"
                                ),
                                span: *span,
                            });
                        }
                    }
                }
            }

            // Case 0.85: Bytes methods
            if let HirExpr::Dot(receiver, method_name, _) = &**callee {
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                if matches!(receiver_kind, LocalKind::Bytes) {
                    if (method_name == "decode" || method_name == "decode_utf8") && args.is_empty()
                    {
                        let r_ty = compile_expr(
                            receiver,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        // `Bytes.decode` validates and copies: the VM hands back a
                        // fresh `String`, so reusing the receiver's buffer would let a
                        // later `write_u8` mutate text that was already decoded, and
                        // invalid UTF-8 would trap instead of failing.
                        let (decode_idx, _, _) = functions["__aipo_bytes_decode"];
                        func.instruction(&Instruction::Call(decode_idx));
                        return Ok(WasmType::I32);
                    }
                    if (method_name == "read_u8"
                        || method_name == "read_i8"
                        || method_name == "read_i16"
                        || method_name == "read_i16_le"
                        || method_name == "read_u16"
                        || method_name == "read_u16_le"
                        || method_name == "read_i32"
                        || method_name == "read_i32_le"
                        || method_name == "read_u32"
                        || method_name == "read_u32_le"
                        || method_name == "read_i64"
                        || method_name == "read_i64_le"
                        || method_name == "read_u64"
                        || method_name == "read_u64_le")
                        && args.len() == 1
                    {
                        let r_ty = compile_expr(
                            receiver,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        let off_ty = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, off_ty, WasmType::I32);
                        func.instruction(&Instruction::I32Add);
                        match method_name.as_str() {
                            "read_u8" => func.instruction(&Instruction::I64Load8U(MemArg {
                                offset: 4,
                                align: 0,
                                memory_index: 0,
                            })),
                            "read_i8" => func.instruction(&Instruction::I64Load8S(MemArg {
                                offset: 4,
                                align: 0,
                                memory_index: 0,
                            })),
                            "read_u16" | "read_u16_le" => {
                                func.instruction(&Instruction::I64Load16U(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }))
                            }
                            "read_i16" | "read_i16_le" => {
                                func.instruction(&Instruction::I64Load16S(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }))
                            }
                            "read_u32" | "read_u32_le" => {
                                func.instruction(&Instruction::I64Load32U(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }))
                            }
                            "read_i32" | "read_i32_le" => {
                                func.instruction(&Instruction::I64Load32S(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }))
                            }
                            "read_i64" | "read_i64_le" | "read_u64" | "read_u64_le" => func
                                .instruction(&Instruction::I64Load(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                })),
                            other => {
                                return Err(WasmCompileError::UnsupportedExpr {
                                    message: format!(
                                        "byte read method `{other}` reached a dispatch arm that does not handle it"
                                    ),
                                    span: *span,
                                });
                            }
                        };
                        return Ok(WasmType::I64);
                    }
                    if (method_name == "write_u8"
                        || method_name == "write_i8"
                        || method_name == "write_i16"
                        || method_name == "write_i16_le"
                        || method_name == "write_u16"
                        || method_name == "write_u16_le"
                        || method_name == "write_i32"
                        || method_name == "write_i32_le"
                        || method_name == "write_u32"
                        || method_name == "write_u32_le"
                        || method_name == "write_i64"
                        || method_name == "write_i64_le"
                        || method_name == "write_u64"
                        || method_name == "write_u64_le")
                        && args.len() == 2
                    {
                        let r_ty = compile_expr(
                            receiver,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, r_ty, WasmType::I32);
                        let off_ty = compile_expr(
                            &args[0].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, off_ty, WasmType::I32);
                        func.instruction(&Instruction::I32Add);
                        let val_ty = compile_expr(
                            &args[1].value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        match method_name.as_str() {
                            "write_u8" | "write_i8" => {
                                coerce_type(func, val_ty, WasmType::I64);
                                func.instruction(&Instruction::I32WrapI64);
                                func.instruction(&Instruction::I32Store8(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }));
                            }
                            "write_i16" | "write_i16_le" | "write_u16" | "write_u16_le" => {
                                coerce_type(func, val_ty, WasmType::I64);
                                func.instruction(&Instruction::I32WrapI64);
                                func.instruction(&Instruction::I32Store16(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }));
                            }
                            "write_i32" | "write_i32_le" | "write_u32" | "write_u32_le" => {
                                coerce_type(func, val_ty, WasmType::I64);
                                func.instruction(&Instruction::I32WrapI64);
                                func.instruction(&Instruction::I32Store(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }));
                            }
                            "write_i64" | "write_i64_le" | "write_u64" | "write_u64_le" => {
                                coerce_type(func, val_ty, WasmType::I64);
                                func.instruction(&Instruction::I64Store(MemArg {
                                    offset: 4,
                                    align: 0,
                                    memory_index: 0,
                                }));
                            }
                            other => {
                                return Err(WasmCompileError::UnsupportedExpr {
                                    message: format!(
                                        "byte write method `{other}` reached a dispatch arm that does not handle it"
                                    ),
                                    span: *span,
                                });
                            }
                        };
                        func.instruction(&Instruction::I64Const(0));
                        return Ok(WasmType::I64);
                    }
                }
            }

            // Case 0.9: Struct method call: `receiver.method(...)` or static `Type.method(...)`
            if let HirExpr::Dot(receiver, method_name, _) = &**callee {
                // A receiver that names a module binding is an instance, not a
                // type: the binding's name is in scope, so it shadows the type.
                let static_type_call = if let HirExpr::Identifier(rec_name, _) = &**receiver {
                    if structs.contains_key(rec_name)
                        && !locals.contains_key(rec_name)
                        && !functions.module_globals.contains_key(rec_name)
                    {
                        Some(rec_name.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(type_name) = static_type_call {
                    let full_name = format!("{type_name}.{method_name}");
                    if let Some(&(func_idx, _, ref fn_type)) = functions.get(&full_name) {
                        let fn_type = fn_type.clone();
                        for (arg, &expected_ty) in args.iter().zip(fn_type.params.iter()) {
                            let actual_ty = compile_expr(
                                &arg.value,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, actual_ty, expected_ty);
                        }
                        func.instruction(&Instruction::Call(func_idx));
                        if fn_type.results.is_empty() {
                            func.instruction(&Instruction::I64Const(0));
                            return Ok(WasmType::I64);
                        } else {
                            return Ok(fn_type.results[0]);
                        }
                    }
                } else {
                    let target_struct_name = match &**receiver {
                        HirExpr::Identifier(rec_name, _) => {
                            locals.get(rec_name).and_then(|(_, _, kind)| match kind {
                                LocalKind::Struct(s_name) => Some(s_name.clone()),
                                _ => None,
                            })
                        }
                        HirExpr::Construct(s_name, ..) => Some(s_name.clone()),
                        _ => None,
                    }
                    .or_else(|| {
                        let candidates: Vec<_> = structs
                            .keys()
                            .filter(|s| functions.contains_key(&format!("{s}.{method_name}")))
                            .cloned()
                            .collect();
                        if candidates.len() == 1 {
                            Some(candidates[0].clone())
                        } else {
                            None
                        }
                    });

                    if let Some(s_name) = target_struct_name {
                        let full_name = format!("{s_name}.{method_name}");
                        if let Some(&(func_idx, _, ref fn_type)) = functions.get(&full_name) {
                            let fn_type = fn_type.clone();
                            // Argument 0 is receiver `self: i32`
                            let r_ty = compile_expr(
                                receiver,
                                func,
                                locals,
                                functions,
                                control_stack,
                                structs,
                                static_strings,
                                table_indices,
                                anon_map,
                                indirect_sigs,
                                alloc_func_idx,
                                async_helpers,
                                struct_depth,
                                call_depth,
                            )?;
                            coerce_type(func, r_ty, WasmType::I32);

                            // Remaining arguments
                            let expected_params = if fn_type.params.len() > 1 {
                                &fn_type.params[1..]
                            } else {
                                &[]
                            };
                            for (arg, &expected_ty) in args.iter().zip(expected_params.iter()) {
                                let actual_ty = compile_expr(
                                    &arg.value,
                                    func,
                                    locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                coerce_type(func, actual_ty, expected_ty);
                            }

                            func.instruction(&Instruction::Call(func_idx));
                            if fn_type.results.is_empty() {
                                func.instruction(&Instruction::I64Const(0));
                                return Ok(WasmType::I64);
                            } else {
                                return Ok(fn_type.results[0]);
                            }
                        }
                    }
                }
            }

            // Case 1: Direct function call
            if let HirExpr::Identifier(func_name, _) = &**callee {
                if func_name == "String" && args.len() == 1 {
                    let (int_to_str_idx, _, _) = functions["__aipo_int_to_str"];
                    let (bool_to_str_idx, _, _) = functions["__aipo_bool_to_str"];
                    let arg = &args[0].value;
                    let arg_kind = infer_expr_kind(arg, locals, functions, table_indices, anon_map);
                    let arg_ty = compile_expr(
                        arg,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    match arg_kind {
                        LocalKind::String => {
                            coerce_type(func, arg_ty, WasmType::I32);
                        }
                        LocalKind::Float => {
                            // Canon renders a Float as text, not as its bits: `1.0`
                            // prints with one decimal and a fraction prints its digits.
                            let (float_to_str_idx, _, _) = functions["__aipo_float_to_str"];
                            coerce_type(func, arg_ty, WasmType::F64);
                            func.instruction(&Instruction::Call(float_to_str_idx));
                        }
                        LocalKind::Int => {
                            coerce_type(func, arg_ty, WasmType::I64);
                            func.instruction(&Instruction::Call(int_to_str_idx));
                        }
                        LocalKind::Bool => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::Call(bool_to_str_idx));
                        }
                        _ => {
                            if arg_ty == WasmType::I64 {
                                func.instruction(&Instruction::Call(int_to_str_idx));
                            } else {
                                coerce_type(func, arg_ty, WasmType::I32);
                            }
                        }
                    }
                    return Ok(WasmType::I32);
                }
                if func_name == "Int" && args.len() == 1 {
                    let (str_to_int_idx, _, _) = functions["__aipo_str_to_int"];
                    let arg = &args[0].value;
                    let arg_kind = infer_expr_kind(arg, locals, functions, table_indices, anon_map);
                    let arg_ty = compile_expr(
                        arg,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    match arg_kind {
                        LocalKind::Int => {
                            coerce_type(func, arg_ty, WasmType::I64);
                        }
                        LocalKind::Float => {
                            coerce_type(func, arg_ty, WasmType::F64);
                            func.instruction(&Instruction::I64TruncF64S);
                        }
                        LocalKind::Bool => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::I64ExtendI32U);
                        }
                        LocalKind::String => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::Call(str_to_int_idx));
                        }
                        _ => {
                            if arg_ty == WasmType::F64 {
                                func.instruction(&Instruction::I64TruncF64S);
                            } else if arg_ty == WasmType::I32 {
                                func.instruction(&Instruction::I64ExtendI32U);
                            } else {
                                coerce_type(func, arg_ty, WasmType::I64);
                            }
                        }
                    }
                    return Ok(WasmType::I64);
                }
                if func_name == "Float" && args.len() == 1 {
                    let (str_to_int_idx, _, _) = functions["__aipo_str_to_int"];
                    let arg = &args[0].value;
                    let arg_kind = infer_expr_kind(arg, locals, functions, table_indices, anon_map);
                    let arg_ty = compile_expr(
                        arg,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    match arg_kind {
                        LocalKind::Float => {
                            coerce_type(func, arg_ty, WasmType::F64);
                        }
                        LocalKind::Int => {
                            coerce_type(func, arg_ty, WasmType::I64);
                            func.instruction(&Instruction::F64ConvertI64S);
                        }
                        LocalKind::Bool => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::F64ConvertI32S);
                        }
                        LocalKind::String => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::Call(str_to_int_idx));
                            func.instruction(&Instruction::F64ConvertI64S);
                        }
                        _ => {
                            if arg_ty == WasmType::I64 {
                                func.instruction(&Instruction::F64ConvertI64S);
                            } else if arg_ty == WasmType::I32 {
                                func.instruction(&Instruction::F64ConvertI32S);
                            } else {
                                coerce_type(func, arg_ty, WasmType::F64);
                            }
                        }
                    }
                    return Ok(WasmType::F64);
                }
                if func_name == "Byte" && args.len() == 1 {
                    let (str_to_int_idx, _, _) = functions["__aipo_str_to_int"];
                    let arg = &args[0].value;
                    let arg_kind = infer_expr_kind(arg, locals, functions, table_indices, anon_map);
                    let arg_ty = compile_expr(
                        arg,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    match arg_kind {
                        LocalKind::Int => {
                            coerce_type(func, arg_ty, WasmType::I64);
                        }
                        LocalKind::Float => {
                            coerce_type(func, arg_ty, WasmType::F64);
                            func.instruction(&Instruction::I64TruncF64S);
                        }
                        LocalKind::String => {
                            coerce_type(func, arg_ty, WasmType::I32);
                            func.instruction(&Instruction::Call(str_to_int_idx));
                        }
                        _ => {
                            if arg_ty == WasmType::F64 {
                                func.instruction(&Instruction::I64TruncF64S);
                            } else if arg_ty == WasmType::I32 {
                                func.instruction(&Instruction::I64ExtendI32U);
                            } else {
                                coerce_type(func, arg_ty, WasmType::I64);
                            }
                        }
                    }

                    // Canon makes an out-of-range `Byte` a recoverable `Failure`,
                    // not a wrap-around. The staged value lives in the same `i64`
                    // scratch family the `math` helpers use, keyed by call depth so
                    // nested `Byte(...)` calls do not overwrite each other.
                    let byte_slot = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(byte_slot));
                    func.instruction(&Instruction::LocalGet(byte_slot));
                    func.instruction(&Instruction::I64Const(0));
                    func.instruction(&Instruction::I64LtS);
                    func.instruction(&Instruction::LocalGet(byte_slot));
                    func.instruction(&Instruction::I64Const(BYTE_MAX));
                    func.instruction(&Instruction::I64GtS);
                    func.instruction(&Instruction::I32Or);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::I32Const(
                        static_strings
                            .get(BYTE_RANGE_MESSAGE)
                            .copied()
                            .unwrap_or_default(),
                    ));
                    func.instruction(&Instruction::GlobalSet(
                        async_helpers.fail_globals.message_idx,
                    ));
                    func.instruction(&Instruction::I32Const(1));
                    func.instruction(&Instruction::GlobalSet(
                        async_helpers.fail_globals.status_idx,
                    ));
                    func.instruction(&Instruction::I64Const(0));
                    func.instruction(&Instruction::LocalSet(byte_slot));
                    func.instruction(&Instruction::End);

                    // The expression's own value is left on the stack; on the
                    // failure path it is zero and the pending status is what the
                    // caller actually branches on.
                    func.instruction(&Instruction::LocalGet(byte_slot));
                    return Ok(WasmType::I64);
                }
                if func_name == "Bytes" && args.len() == 1 {
                    // `Bytes(count)` takes the byte count; canon has no string overload,
                    // and the VM raises a type mismatch for one. Refusing it here keeps
                    // Wasm from building a buffer out of a string pointer.
                    let arg_kind =
                        infer_expr_kind(&args[0].value, locals, functions, table_indices, anon_map);
                    if matches!(arg_kind, LocalKind::String) {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "`Bytes(count)` expects an Int, not a String".into(),
                            span: args[0].value.span(),
                        });
                    }
                    let (bytes_new_idx, _, _) = functions["__aipo_bytes_new"];
                    let len_ty = compile_expr(
                        &args[0].value,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, len_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(bytes_new_idx));
                    return Ok(WasmType::I32);
                }
                if !locals.contains_key(func_name) && functions.contains_key(func_name) {
                    // A written parameter contract is checked before the call. Wasm has
                    // no runtime type tags, so the check is static: an argument whose
                    // kind provably contradicts the declared type would violate the
                    // contract at the boundary, and the VM raises exactly that fault.
                    // Refusing it here keeps the two backends from disagreeing about a
                    // program instead of only about its output.
                    check_declared_contracts(
                        func_name,
                        args,
                        locals,
                        functions,
                        table_indices,
                        anon_map,
                        structs,
                        *span,
                    )?;
                    let (func_idx, _, ref fn_type) = functions[func_name];
                    // Named arguments are reordered into declaration order before
                    // anything is evaluated. `scale(factor = 5, x = 4)` otherwise passed
                    // 5 as `x`, which is what made the result 25 instead of 20.
                    let ordered: Vec<Option<&HirCallArg>> = {
                        let names = functions.param_names.get(func_name);
                        (0..fn_type.params.len())
                            .map(|position| {
                                let by_name = names.and_then(|names| names.get(position)).and_then(
                                    |param_name| {
                                        args.iter().find(|arg| {
                                            arg.name.as_deref() == Some(param_name.as_str())
                                        })
                                    },
                                );
                                by_name.or_else(|| {
                                    // A positional argument keeps its written position,
                                    // counted over the unnamed prefix only.
                                    let positional_index =
                                        args.iter().take_while(|arg| arg.name.is_none()).count();
                                    if position < positional_index {
                                        args.get(position)
                                    } else {
                                        None
                                    }
                                })
                            })
                            .collect()
                    };
                    // Tolerate named/defaults arity mismatches by padding with zero defaults.
                    //
                    // A default may name an earlier parameter (`label(name, tag = name)`),
                    // so the parameters already passed become locals while the later
                    // defaults are compiled.
                    let nparams = fn_type.params.len();
                    let mut default_locals = locals.clone();
                    for (position, &expected_ty) in fn_type.params.iter().enumerate() {
                        match ordered.get(position).copied().flatten() {
                            Some(arg) => {
                                let actual_ty = compile_expr(
                                    &arg.value,
                                    func,
                                    &default_locals,
                                    functions,
                                    control_stack,
                                    structs,
                                    static_strings,
                                    table_indices,
                                    anon_map,
                                    indirect_sigs,
                                    alloc_func_idx,
                                    async_helpers,
                                    struct_depth,
                                    call_depth,
                                )?;
                                coerce_type(func, actual_ty, expected_ty);
                                if let Some(param_name) = functions
                                    .param_names
                                    .get(func_name)
                                    .and_then(|names| names.get(position))
                                {
                                    // A later default may name this parameter, so its value
                                    // is also kept in a scratch slot of the same
                                    // representation. The stack copy stays where the call
                                    // expects it.
                                    let slot = match expected_ty {
                                        WasmType::F64 => {
                                            locals[&format!("__f64_temp_{}", call_depth.min(7))].0
                                        }
                                        WasmType::I32 => {
                                            locals[&format!("__call_temp_{}", call_depth.min(7))].0
                                        }
                                        WasmType::I64 => {
                                            locals[&format!("__i64_temp_{}", call_depth.min(7))].0
                                        }
                                    };
                                    func.instruction(&Instruction::LocalTee(slot));
                                    default_locals.insert(
                                        param_name.clone(),
                                        (slot, expected_ty, LocalKind::Unknown),
                                    );
                                }
                            }
                            None => {
                                let default = functions
                                    .defaults
                                    .get(func_name)
                                    .and_then(|row| row.get(position))
                                    .and_then(|value| value.as_ref());
                                if let Some(default) = default {
                                    let d_ty = compile_expr(
                                        default,
                                        func,
                                        &default_locals,
                                        functions,
                                        control_stack,
                                        structs,
                                        static_strings,
                                        table_indices,
                                        anon_map,
                                        indirect_sigs,
                                        alloc_func_idx,
                                        async_helpers,
                                        struct_depth,
                                        call_depth,
                                    )?;
                                    coerce_type(func, d_ty, expected_ty);
                                    // A later default can name this parameter too
                                    // (`label(name = "anon", tag = name)`), so the value
                                    // this default produced stays reachable by name.
                                    if let Some(param_name) = functions
                                        .param_names
                                        .get(func_name)
                                        .and_then(|names| names.get(position))
                                    {
                                        let slot = match expected_ty {
                                            WasmType::F64 => {
                                                locals[&format!("__f64_temp_{}", call_depth.min(7))]
                                                    .0
                                            }
                                            WasmType::I32 => {
                                                locals
                                                    [&format!("__call_temp_{}", call_depth.min(7))]
                                                    .0
                                            }
                                            WasmType::I64 => {
                                                locals[&format!("__i64_temp_{}", call_depth.min(7))]
                                                    .0
                                            }
                                        };
                                        func.instruction(&Instruction::LocalTee(slot));
                                        default_locals.insert(
                                            param_name.clone(),
                                            (slot, expected_ty, LocalKind::Unknown),
                                        );
                                    }
                                } else {
                                    match expected_ty {
                                        WasmType::F64 => {
                                            func.instruction(&Instruction::F64Const(0.0.into()));
                                        }
                                        WasmType::I32 => {
                                            func.instruction(&Instruction::I32Const(0));
                                        }
                                        WasmType::I64 => {
                                            func.instruction(&Instruction::I64Const(0));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // If too many args, drop extras.
                    for arg in args.iter().skip(nparams) {
                        let at = compile_expr(
                            &arg.value,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        let _ = at;
                        func.instruction(&Instruction::Drop);
                    }
                    func.instruction(&Instruction::Call(func_idx));
                    // A function with no results pushes nothing, and the caller's
                    // `Drop` (or any consumer) would then read the stack as if a
                    // value were there. Materialize the unit value the rest of the
                    // backend expects so call sites stay uniform.
                    return Ok(match fn_type.results.first().copied() {
                        Some(ty) => ty,
                        None => {
                            func.instruction(&Instruction::I64Const(0));
                            WasmType::I64
                        }
                    });
                }
            }

            // Case 2: Indirect Call (call_indirect) via Table 0
            let temp_name = format!("__call_temp_{}", call_depth.min(7));
            let call_temp = locals[&temp_name].0;
            let callee_ty = compile_expr(
                callee,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth + 1,
            )?;
            coerce_type(func, callee_ty, WasmType::I32);
            func.instruction(&Instruction::LocalSet(call_temp));

            // Install the callee's environment, keeping the caller's for after the
            // call. A raw table index never reaches here: every function value is a
            // record, so offset 4 is always the environment.
            let depth = call_depth.min(7);
            let env_save = locals[&format!("__env_save_{depth}")].0;
            func.instruction(&Instruction::GlobalGet(async_helpers.env_global));
            func.instruction(&Instruction::LocalSet(env_save));
            func.instruction(&Instruction::LocalGet(call_temp));
            func.instruction(&Instruction::I32Load(MemArg {
                offset: 4,
                align: 2,
                memory_index: 0,
            }));
            func.instruction(&Instruction::GlobalSet(async_helpers.env_global));

            // Determine target signature
            let mut return_after_indirect: Option<(u32, Vec<WasmType>, Option<WasmType>)> = None;
            // The callee is a value whose signature this frame cannot see, so the
            // result's real kind is only in the record. It is read after the call.
            let result_kind_unknown = indirect_result_is_dynamic(callee, locals, functions);
            let (_type_idx, expected_params, ret_ty) =
                if let HirExpr::Identifier(name, _) = &**callee {
                    if let Some((_, _, LocalKind::Fn(t_idx))) = locals.get(name) {
                        let fn_sig = &functions
                            .values()
                            .find(|(_, type_idx, _)| type_idx == t_idx)
                            .unwrap()
                            .2;
                        (
                            *t_idx,
                            fn_sig.params.clone(),
                            fn_sig.results.first().copied(),
                        )
                    } else if let Some((_, t_idx, fn_sig)) = functions
                        .module_globals
                        .get(name)
                        .and_then(|(_, _, kind)| match kind {
                            LocalKind::Fn(t_idx) => functions
                                .values()
                                .find(|(_, type_idx, _)| type_idx == t_idx),
                            _ => None,
                        })
                    {
                        (
                            *t_idx,
                            fn_sig.params.clone(),
                            fn_sig.results.first().copied(),
                        )
                    } else if let Some((_, t_idx, fn_sig)) = functions.get(name) {
                        (
                            *t_idx,
                            fn_sig.params.clone(),
                            fn_sig.results.first().copied(),
                        )
                    } else {
                        let params = vec![WasmType::I64; args.len()];
                        let ret = Some(WasmType::I64);
                        let t_idx = indirect_sigs.get(&args.len()).copied().unwrap_or(0);
                        (t_idx, params, ret)
                    }
                } else if let HirExpr::Fn(func_expr) = &**callee {
                    let anon_name = &anon_map[&func_expr.span];
                    let (_, t_idx, fn_sig) = &functions[anon_name];
                    (
                        *t_idx,
                        fn_sig.params.clone(),
                        fn_sig.results.first().copied(),
                    )
                } else {
                    // A method reached through an untyped parameter (`x: Interface`
                    // is not a struct layout, so the receiver's kind is unknown)
                    // still has to answer its own result type: defaulting to `i64`
                    // truncated a `String` handle into a number.
                    if let HirExpr::Dot(_, method_name, _) = &**callee {
                        let candidate = structs
                            .keys()
                            .map(|s| format!("{s}.{method_name}"))
                            .find(|full| functions.contains_key(full));
                        if let Some(full) = candidate
                            && let Some((_, t_idx, fn_sig)) = functions.get(&full)
                        {
                            return_after_indirect = Some((
                                *t_idx,
                                fn_sig.params.clone(),
                                fn_sig.results.first().copied(),
                            ));
                        }
                    }
                    match return_after_indirect.take() {
                        Some(sig) => sig,
                        None => {
                            let params = vec![WasmType::I64; args.len()];
                            let ret = Some(WasmType::I64);
                            let t_idx = indirect_sigs.get(&args.len()).copied().unwrap_or(0);
                            (t_idx, params, ret)
                        }
                    }
                };

            // Arguments cross the boundary in the uniform ABI, where the table
            // entry narrows them back to the callee's representation.
            let _ = expected_params;
            for arg in args {
                let actual_ty = compile_expr(
                    &arg.value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth + 1,
                )?;
                emit_to_abi(func, actual_ty);
            }

            // Push table index and emit CallIndirect
            func.instruction(&Instruction::LocalGet(call_temp));
            func.instruction(&Instruction::I32Load(MemArg {
                offset: 0,
                align: 2,
                memory_index: 0,
            }));
            func.instruction(&Instruction::CallIndirect {
                type_index: indirect_sigs[&args.len()],
                table_index: 0,
            });
            let result_ty = ret_ty.unwrap_or(WasmType::I64);
            // The entry answers on the uniform ABI, so staging is always `i64`; the
            // narrowing to the expected type happens after the environment is back.
            let ret_slot = locals[&format!("__env_ret_i64_{depth}")].0;
            func.instruction(&Instruction::LocalSet(ret_slot));
            func.instruction(&Instruction::LocalGet(env_save));
            func.instruction(&Instruction::GlobalSet(async_helpers.env_global));
            func.instruction(&Instruction::LocalGet(ret_slot));
            emit_from_abi(func, result_ty);
            if result_kind_unknown {
                let dyn_slot = locals[&format!("__dyn_kind_{depth}")].0;
                func.instruction(&Instruction::LocalGet(call_temp));
                func.instruction(&Instruction::I32Load(MemArg {
                    offset: 8,
                    align: 2,
                    memory_index: 0,
                }));
                func.instruction(&Instruction::LocalSet(dyn_slot));
            }
            Ok(result_ty)
        }
        HirExpr::Dict(entries, _span) => {
            let (dict_new_idx, _, _) = functions["__aipo_dict_new"];
            let (dict_set_idx, _, _) = functions["__aipo_dict_set"];
            let (string_hash_idx, _, _) = functions["__aipo_string_hash"];

            let dict_temp_name = format!("__dict_temp_{}", struct_depth.min(7));
            let dict_temp = locals[&dict_temp_name].0;

            if entries.is_empty() {
                func.instruction(&Instruction::I32Const(4));
                func.instruction(&Instruction::Call(dict_new_idx));
                func.instruction(&Instruction::LocalSet(dict_temp));
                func.instruction(&Instruction::LocalGet(dict_temp));
                return Ok(WasmType::I32);
            }

            // Reserve one slot per entry; over-allocating is safe since the
            // entry count tracks actual use.
            func.instruction(&Instruction::I32Const(entries.len() as i32));
            func.instruction(&Instruction::Call(dict_new_idx));
            func.instruction(&Instruction::LocalSet(dict_temp));

            for (key, value) in entries {
                func.instruction(&Instruction::LocalGet(dict_temp));

                // The entry keeps both keys: the hash lookup compares, and the raw
                // value is what `keys()` and dict iteration hand back.
                compile_dict_key_pair(
                    key,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                let _ = (string_hash_idx,);

                // A nested dictionary needs its own scratch slot: with the same depth
                // it would overwrite the outer dictionary's handle and the outer
                // `dict_set` would then write into the wrong block.
                let val_ty = compile_expr(
                    value,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth + 1,
                    call_depth,
                )?;
                emit_to_abi(func, val_ty);
                func.instruction(&Instruction::Call(dict_set_idx));
                func.instruction(&Instruction::Drop);
            }

            func.instruction(&Instruction::LocalGet(dict_temp));
            Ok(WasmType::I32)
        }
        HirExpr::Await(inner, _span) => {
            // Compile the inner expression — should produce task_ptr (I32)
            let inner_ty = compile_expr(
                inner,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            // Coerce to I32 if needed (task handle is an I32 pointer)
            coerce_type(func, inner_ty, WasmType::I32);
            // Call __aipo_await(task_ptr) -> i64
            func.instruction(&Instruction::Call(async_helpers.await_idx));
            Ok(WasmType::I64)
        }
        HirExpr::Construct(type_name, fields, span) => {
            if let Some(struct_layout) = structs.get(type_name) {
                let temp_name = format!("__struct_temp_{}", struct_depth.min(7));
                let struct_temp = locals[&temp_name].0;

                // Allocate memory block for instance
                func.instruction(&Instruction::I32Const(struct_layout.size as i32));
                func.instruction(&Instruction::Call(alloc_func_idx));
                func.instruction(&Instruction::LocalSet(struct_temp));

                // If type_name is an enum variant, record the variant name string pointer at offset 0
                if let Some(&str_ptr) = static_strings.get(type_name) {
                    func.instruction(&Instruction::LocalGet(struct_temp));
                    func.instruction(&Instruction::I32Const(str_ptr));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: 0,
                        align: 2,
                        memory_index: 0,
                    }));
                }

                // An enum variant carries its name pointer at offset 0, so a
                // positional field starts after it: writing at `i * 8` overwrote the
                // variant tag, and `match` then failed to recognize the variant.
                let positional_base: u32 = if type_name.contains('.') { 8 } else { 0 };
                // A field the constructor omits takes its declared default. Without
                // this the slot kept whatever the allocator returned.
                for (name, (field_offset, field_ty)) in &struct_layout.fields {
                    if fields
                        .iter()
                        .any(|(given, _)| given.as_deref() == Some(name.as_str()))
                    {
                        continue;
                    }
                    let Some(default) = functions
                        .field_defaults
                        .get(&format!("{type_name}.{name}"))
                        .cloned()
                    else {
                        continue;
                    };
                    func.instruction(&Instruction::LocalGet(struct_temp));
                    let d_ty = compile_expr(
                        &default,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth + 1,
                        call_depth,
                    )?;
                    coerce_type(func, d_ty, *field_ty);
                    match field_ty {
                        WasmType::F64 => {
                            func.instruction(&Instruction::F64Store(MemArg {
                                offset: *field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                        WasmType::I32 => {
                            func.instruction(&Instruction::I32Store(MemArg {
                                offset: *field_offset as u64,
                                align: 2,
                                memory_index: 0,
                            }));
                        }
                        WasmType::I64 => {
                            func.instruction(&Instruction::I64Store(MemArg {
                                offset: *field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                    }
                }

                // Initialize fields
                for (i, (maybe_name, field_expr)) in fields.iter().enumerate() {
                    let positional = positional_base + (i as u32) * 8;
                    let (field_offset, field_ty) = if let Some(name) = maybe_name {
                        struct_layout
                            .fields
                            .get(name)
                            .copied()
                            .unwrap_or((positional, WasmType::I64))
                    } else {
                        // Positional initialization
                        (positional, WasmType::I64)
                    };

                    func.instruction(&Instruction::LocalGet(struct_temp));
                    let val_ty = compile_expr(
                        field_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth + 1,
                        call_depth,
                    )?;
                    coerce_type(func, val_ty, field_ty);
                    match field_ty {
                        WasmType::F64 => {
                            func.instruction(&Instruction::F64Store(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                        WasmType::I32 => {
                            func.instruction(&Instruction::I32Store(MemArg {
                                offset: field_offset as u64,
                                align: 2,
                                memory_index: 0,
                            }));
                        }
                        WasmType::I64 => {
                            func.instruction(&Instruction::I64Store(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                    }
                }

                // Canon: `Type{...}` runs `init` when the type declares one. The instance
                // is built first so `init` observes and overwrites the declared fields.
                //
                // Each argument is evaluated once into a scratch slot before the call. A
                // default may name an earlier parameter (`mirror = value`), so the
                // parameter names are in scope while defaults are compiled.
                let init_name = format!("{type_name}.init");
                if let Some(&(init_idx, _, ref init_sig)) = functions.get(&init_name) {
                    let init_sig = init_sig.clone();
                    let mut arg_locals = locals.clone();
                    let mut staged: Vec<Option<u32>> = Vec::new();
                    // Construction entries may be named and out of order, so a parameter
                    // resolves by its own name first and only then by declaration
                    // position. Reading by position alone passed `name`'s expression as
                    // `id` when the caller wrote `T{name = "bo", id = 2}`.
                    let init_param_names = functions
                        .param_names
                        .get(&init_name)
                        .cloned()
                        .unwrap_or_default();
                    for (position, &expected_ty) in init_sig.params.iter().enumerate().skip(1) {
                        let named = init_param_names.get(position).and_then(|param_name| {
                            fields.iter().find_map(|(field_name, expression)| {
                                (field_name.as_deref() == Some(param_name.as_str()))
                                    .then_some(expression)
                            })
                        });
                        let written = named
                            .or_else(|| fields.get(position - 1).map(|(_, expression)| expression));
                        let default = functions
                            .defaults
                            .get(&init_name)
                            .and_then(|row| row.get(position))
                            .and_then(|value| value.as_ref());
                        let Some(expression) = written.or(default) else {
                            staged.push(None);
                            continue;
                        };
                        let arg_ty = compile_expr(
                            expression,
                            func,
                            &arg_locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth + 1,
                            call_depth,
                        )?;
                        coerce_type(func, arg_ty, expected_ty);
                        // Each argument needs its own slot: sharing one would let a later
                        // argument overwrite an earlier one before the call.
                        let scratch =
                            locals[&format!("__i64_temp_{}", (call_depth + position).min(7))].0;
                        func.instruction(&Instruction::LocalSet(scratch));
                        staged.push(Some(scratch));
                        arg_locals.insert(
                            functions
                                .param_names
                                .get(&init_name)
                                .and_then(|names| names.get(position))
                                .cloned()
                                .unwrap_or_default(),
                            (scratch, expected_ty, LocalKind::Unknown),
                        );
                    }

                    // Receiver first, then every argument in declaration order.
                    func.instruction(&Instruction::LocalGet(struct_temp));
                    for (position, &expected_ty) in init_sig.params.iter().enumerate().skip(1) {
                        match staged[position - 1] {
                            Some(slot) => {
                                func.instruction(&Instruction::LocalGet(slot));
                            }
                            None => match expected_ty {
                                WasmType::F64 => {
                                    func.instruction(&Instruction::F64Const(0.0.into()));
                                }
                                WasmType::I32 => {
                                    func.instruction(&Instruction::I32Const(0));
                                }
                                WasmType::I64 => {
                                    func.instruction(&Instruction::I64Const(0));
                                }
                            },
                        }
                    }
                    func.instruction(&Instruction::Call(init_idx));
                    if !init_sig.results.is_empty() {
                        func.instruction(&Instruction::Drop);
                    }
                }

                // Canon verifies `invariant()` at the end of construction, observing
                // exactly what `init` assigned. A violated invariant traps, because the
                // instance must never be published in a state canon forbids.
                let invariant_name = format!("{type_name}.invariant");
                if let Some(&(inv_idx, _, _)) = functions.get(&invariant_name) {
                    func.instruction(&Instruction::LocalGet(struct_temp));
                    func.instruction(&Instruction::Call(inv_idx));
                    func.instruction(&Instruction::I32Eqz);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    crate::runtime::emit_trap(func, crate::runtime::PANIC_TYPE);
                    func.instruction(&Instruction::End);
                }

                // Return instance pointer
                func.instruction(&Instruction::LocalGet(struct_temp));
                Ok(WasmType::I32)
            } else {
                Err(WasmCompileError::UnsupportedExpr {
                    message: format!("unknown struct type `{type_name}`"),
                    span: *span,
                })
            }
        }
        HirExpr::Dot(receiver, field_name, span) => {
            // Fields of the `url.parse` component dict read through the dict
            // helpers, keyed by the field name.
            if matches!(
                field_name.as_str(),
                "href"
                    | "origin"
                    | "protocol"
                    | "username"
                    | "password"
                    | "host"
                    | "hostname"
                    | "port"
                    | "pathname"
                    | "search"
                    | "hash"
            ) && matches!(
                infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                LocalKind::Dict(ref k, ref v)
                    if matches!(**k, LocalKind::String) && matches!(**v, LocalKind::String)
            ) {
                // Only the url dict reaches here: the semantic analyzer
                // rejects member access on an ordinary Dict, so a
                // Dict(String, String) receiver with a url field name is the
                // parse result. Guard on the receiver being a parse call or a
                // local bound to one by checking the kind chain is enough for
                // the analyzer-approved programs.
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                func.instruction(&Instruction::I32Const(
                    static_strings
                        .get(field_name.as_str())
                        .copied()
                        .unwrap_or_default(),
                ));
                let (hash_idx, _, _) = functions["__aipo_string_hash"];
                func.instruction(&Instruction::Call(hash_idx));
                let (lookup_idx, _, _) = functions["__aipo_dict_lookup"];
                func.instruction(&Instruction::Call(lookup_idx));
                func.instruction(&Instruction::I32WrapI64);
                return Ok(WasmType::I32);
            }
            // Field and `len` reads on a Json node go through the tag-aware
            // helpers.
            if matches!(
                infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                LocalKind::Json
            ) {
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                if field_name == "len" {
                    let (idx, _, _) = functions["__aipo_json_len"];
                    func.instruction(&Instruction::Call(idx));
                    return Ok(WasmType::I64);
                }
                func.instruction(&Instruction::I32Const(
                    static_strings
                        .get(field_name.as_str())
                        .copied()
                        .unwrap_or_default(),
                ));
                let (idx, _, _) = functions["__aipo_json_get"];
                func.instruction(&Instruction::Call(idx));
                return Ok(WasmType::I32);
            }
            // `Rng.seed` / `Rng.step` read the backing dict entries.
            if matches!(field_name.as_str(), "seed" | "step")
                && matches!(
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                    LocalKind::Struct(name) if name == "Rng"
                )
            {
                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                func.instruction(&Instruction::I32Const(
                    static_strings
                        .get(field_name.as_str())
                        .copied()
                        .unwrap_or_default(),
                ));
                let (hash_idx, _, _) = functions["__aipo_string_hash"];
                func.instruction(&Instruction::Call(hash_idx));
                let (lookup_idx, _, _) = functions["__aipo_dict_lookup"];
                func.instruction(&Instruction::Call(lookup_idx));
                return Ok(WasmType::I64);
            }
            if let HirExpr::Identifier(rec_name, _) = &**receiver {
                let candidate_variant = format!("{rec_name}.{field_name}");
                if let Some(variant_layout) = structs.get(&candidate_variant)
                    && let Some(&str_ptr) = static_strings.get(&candidate_variant)
                {
                    let temp_name = format!("__struct_temp_{}", struct_depth.min(7));
                    let struct_temp = locals[&temp_name].0;

                    func.instruction(&Instruction::I32Const(variant_layout.size as i32));
                    func.instruction(&Instruction::Call(alloc_func_idx));
                    func.instruction(&Instruction::LocalSet(struct_temp));

                    func.instruction(&Instruction::LocalGet(struct_temp));
                    func.instruction(&Instruction::I32Const(str_ptr));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: 0,
                        align: 2,
                        memory_index: 0,
                    }));

                    func.instruction(&Instruction::LocalGet(struct_temp));
                    return Ok(WasmType::I32);
                }
            }

            let receiver_struct_name = match &**receiver {
                HirExpr::Identifier(name, _) => {
                    locals.get(name).and_then(|(_, _, kind)| match kind {
                        LocalKind::Struct(s_name) => Some(s_name.as_str()),
                        _ => None,
                    })
                }
                _ => None,
            };

            // The kind comes from `infer_expr_kind` rather than from `locals` alone,
            // because a module binding lives in a global and a call result has no
            // local at all. Reading only `locals` classified `w.len()` on a
            // module-scope string as a byte length.
            let is_string_receiver = matches!(
                infer_expr_kind(receiver, locals, functions, table_indices, anon_map),
                LocalKind::String
            );

            if field_name == "len"
                && (is_string_receiver
                    || (receiver_struct_name.is_none()
                        && !structs.values().any(|s| s.fields.contains_key("len"))))
            {
                // Lists and Ranges expose their element count through the
                // runtime helpers rather than the static string length path.
                let receiver_kind =
                    infer_expr_kind(receiver, locals, functions, table_indices, anon_map);
                // An element read of a dictionary with no learned element kind is a
                // container in practice, so `.len` reads the list header.
                let unresolved_dict_read = matches!(receiver_kind, LocalKind::Unknown)
                    && matches!(
                        &**receiver,
                        HirExpr::Index(base, _, _)
                            if matches!(
                                infer_expr_kind(base, locals, functions, table_indices, anon_map),
                                LocalKind::Dict(..)
                            )
                    );
                if matches!(receiver_kind, LocalKind::List(_)) || unresolved_dict_read {
                    let (list_len_idx, _, _) = functions["__aipo_list_len"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(list_len_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::Dict(..)) {
                    let (dict_len_idx, _, _) = functions["__aipo_dict_len"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(dict_len_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::Range) {
                    let (range_len_idx, _, _) = functions["__aipo_range_len"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(range_len_idx));
                    return Ok(WasmType::I64);
                }
                if matches!(receiver_kind, LocalKind::Bytes) {
                    let (bytes_len_idx, _, _) = functions["__aipo_bytes_len"];
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(bytes_len_idx));
                    return Ok(WasmType::I64);
                }

                let r_ty = compile_expr(
                    receiver,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, r_ty, WasmType::I32);
                if is_string_receiver {
                    // `len` on a `String` counts code points, not UTF-8 bytes;
                    // the pool header stores the byte length.
                    let (str_len_idx, _, _) = functions["__aipo_str_len"];
                    func.instruction(&Instruction::Call(str_len_idx));
                    return Ok(WasmType::I64);
                }
                func.instruction(&Instruction::I32Load(MemArg {
                    offset: 0,
                    align: 2,
                    memory_index: 0,
                }));
                func.instruction(&Instruction::I64ExtendI32U);
                Ok(WasmType::I64)
            } else {
                let field_info = if let Some(s_name) = receiver_struct_name {
                    structs
                        .get(s_name)
                        .and_then(|s| s.fields.get(field_name).copied())
                } else {
                    structs
                        .values()
                        .find_map(|s| s.fields.get(field_name).copied())
                };

                if let Some((field_offset, ty)) = field_info {
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    match ty {
                        WasmType::F64 => {
                            func.instruction(&Instruction::F64Load(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                            Ok(WasmType::F64)
                        }
                        WasmType::I32 => {
                            func.instruction(&Instruction::I32Load(MemArg {
                                offset: field_offset as u64,
                                align: 2,
                                memory_index: 0,
                            }));
                            Ok(WasmType::I32)
                        }
                        WasmType::I64 => {
                            func.instruction(&Instruction::I64Load(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                            Ok(WasmType::I64)
                        }
                    }
                } else if field_name == "message" {
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    Ok(WasmType::I32)
                } else if field_name == "total_seconds" {
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::F64);
                    Ok(WasmType::F64)
                } else if field_name == "wait" || field_name == "all" || field_name == "spawn" {
                    let r_ty = compile_expr(
                        receiver,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, r_ty, WasmType::I32);
                    func.instruction(&Instruction::Drop);
                    let (list_new_idx, _, _) = functions["__aipo_list_new"];
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::Call(list_new_idx));
                    Ok(WasmType::I32)
                } else {
                    Err(WasmCompileError::UnsupportedExpr {
                        message: format!("unknown field `{field_name}` on struct"),
                        span: *span,
                    })
                }
            }
        }
        HirExpr::OrElse(left, right, span) => {
            // `a or_else b`: evaluate `a`; if a failure is pending, clear the
            // flag and evaluate `b` instead.
            //
            // Both branches store through an i64 scratch local and agree on an
            // i64 result on the stack, so the `if` type-checks regardless of
            // which branch runs.
            let l_result_ty = infer_expr_type(left, locals, functions, structs, table_indices)?;
            let r_result_ty = infer_expr_type(right, locals, functions, structs, table_indices)?;
            let l_kind = infer_expr_kind(left, locals, functions, table_indices, anon_map);
            let r_kind = infer_expr_kind(right, locals, functions, table_indices, anon_map);
            // Two `i32` handles can still render differently (`Bytes` as
            // `<bytes>`, a `String` as its payload), and `or_else` here keeps the
            // left kind, so a fallback of the other handle would print wrong
            // unless the backend refuses the program instead of guessing.
            if ambiguous_i32_kinds(&l_kind, &r_kind) {
                return Err(WasmCompileError::UnsupportedExpr {
                    message: "`or_else` with operands of different types".into(),
                    span: *span,
                });
            }
            // `or_else` is dynamically typed: canon lets `Int or_else String`
            // yield either. Wasm has one static type per expression, so a
            // heterogeneous fallback would need boxing.
            //
            // One kind of difference is not ambiguous, though: a primary whose
            // kind cannot be resolved (`task.timeout(...)`, a call whose return
            // kind is unknown) is tracked as `i64`, while the fallback carries
            // the real kind. Taking the *unresolved* side's type would print a
            // String handle as a pointer (`1056`), which is how
            // `parse_age(x) or_else "fallback"` first broke. The resolved side
            // wins there; two resolved, conflicting kinds stay a refusal.
            // `T? or_else T` (a `dict.get` fallback, say) shares one
            // representation once the nullable wrapper is stripped.
            fn strip_nullable(kind: &LocalKind) -> &LocalKind {
                match kind {
                    LocalKind::Nullable(inner) | LocalKind::Cell(_, inner) => strip_nullable(inner),
                    other => other,
                }
            }
            let same_unwrapped = strip_nullable(&l_kind) == strip_nullable(&r_kind);
            let result_ty = if l_result_ty == r_result_ty {
                l_result_ty
            } else if same_unwrapped {
                kind_wasm_type(&l_kind)
            } else {
                match (
                    matches!(l_kind, LocalKind::Unknown),
                    matches!(r_kind, LocalKind::Unknown),
                ) {
                    (true, false) => r_result_ty,
                    (false, true) => l_result_ty,
                    _ => {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "`or_else` with operands of different types".into(),
                            span: *span,
                        });
                    }
                }
            };
            let fg = async_helpers.fail_globals;
            // Staging slot for the primary value. Indexed by call nesting, which
            // bounds how deeply `or_else` can appear inside itself; using a
            // struct-nesting counter here could exceed the eight allocated slots
            // and reference a local the function never declared.
            let or_else_depth = call_depth;

            let l_ty = compile_expr(
                left,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            emit_to_abi(func, l_ty);

            // Save the primary value, then branch on the failure flag.
            func.instruction(&Instruction::LocalSet(
                locals[&format!("__or_else_temp_{}", or_else_depth.min(7))].0,
            ));
            func.instruction(&Instruction::GlobalGet(fg.status_idx));
            func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));

            // Failure pending: clear the flag and use the fallback.
            func.instruction(&Instruction::I32Const(0));
            func.instruction(&Instruction::GlobalSet(fg.status_idx));
            let r_ty = compile_expr(
                right,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            emit_to_abi(func, r_ty);

            func.instruction(&Instruction::Else);
            // No failure: use the saved primary value.
            func.instruction(&Instruction::LocalGet(
                locals[&format!("__or_else_temp_{}", or_else_depth.min(7))].0,
            ));
            func.instruction(&Instruction::End);

            // Both branches produced i64; narrow to the inferred result type. The
            // staging slot holds an `f64` as its bit pattern, so this is a
            // reinterpretation, not a numeric cast.
            emit_from_abi(func, result_ty);
            Ok(result_ty)
        }
        HirExpr::List(elements, _span) => {
            let (list_new_idx, _, _) = functions["__aipo_list_new"];
            let (list_set_idx, _, _) = functions["__aipo_list_set"];

            let list_temp_name = format!("__list_temp_{}", struct_depth.min(7));
            let list_temp = locals[&list_temp_name].0;

            if elements.is_empty() {
                func.instruction(&Instruction::I32Const(0));
                func.instruction(&Instruction::Call(list_new_idx));
                func.instruction(&Instruction::LocalSet(list_temp));
                func.instruction(&Instruction::LocalGet(list_temp));
                return Ok(WasmType::I32);
            }

            // Determine the element type so every slot can be coerced uniformly.
            let _elem_ty = elements
                .iter()
                .map(|e| infer_expr_type(e, locals, functions, structs, table_indices))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .reduce(|acc, ty| {
                    if acc == WasmType::F64 || ty == WasmType::F64 {
                        WasmType::F64
                    } else {
                        acc
                    }
                })
                .unwrap_or(WasmType::I64);

            func.instruction(&Instruction::I32Const(elements.len() as i32));
            func.instruction(&Instruction::Call(list_new_idx));
            func.instruction(&Instruction::LocalSet(list_temp));

            for (i, element) in elements.iter().enumerate() {
                func.instruction(&Instruction::LocalGet(list_temp));
                func.instruction(&Instruction::I32Const(i as i32));
                // A nested list literal needs its own scratch slot: at the same depth
                // it overwrote the outer list's handle, and the outer `list_set` then
                // wrote into the inner block.
                let val_ty = compile_expr(
                    element,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth + 1,
                    call_depth,
                )?;
                emit_to_abi(func, val_ty);
                func.instruction(&Instruction::Call(list_set_idx));
                func.instruction(&Instruction::Drop);
            }

            func.instruction(&Instruction::LocalGet(list_temp));
            Ok(WasmType::I32)
        }
        HirExpr::Index(target, index, span) => {
            let target_kind = infer_expr_kind(target, locals, functions, table_indices, anon_map);

            // A Json node reads through the tag-aware helpers: a String index
            // looks a dict key up, an Int index reads a list element.
            if matches!(target_kind, LocalKind::Json) {
                if matches!(&**index, HirExpr::Binary(BinaryOp::Range, ..)) {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "slicing a `json.parse` value is not implemented; \
                                 use --engine=vm"
                            .into(),
                        span: *span,
                    });
                }
                let index_kind = infer_expr_kind(index, locals, functions, table_indices, anon_map);
                fn unwrap_index_kind(kind: &LocalKind) -> &LocalKind {
                    match kind {
                        LocalKind::Cell(_, inner) | LocalKind::Nullable(inner) => {
                            unwrap_index_kind(inner)
                        }
                        other => other,
                    }
                }
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);
                match unwrap_index_kind(&index_kind) {
                    LocalKind::String => {
                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I32);
                        let (idx, _, _) = functions["__aipo_json_get"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I32);
                    }
                    LocalKind::Int => {
                        let i_ty = compile_expr(
                            index,
                            func,
                            locals,
                            functions,
                            control_stack,
                            structs,
                            static_strings,
                            table_indices,
                            anon_map,
                            indirect_sigs,
                            alloc_func_idx,
                            async_helpers,
                            struct_depth,
                            call_depth,
                        )?;
                        coerce_type(func, i_ty, WasmType::I64);
                        let (idx, _, _) = functions["__aipo_json_index"];
                        func.instruction(&Instruction::Call(idx));
                        return Ok(WasmType::I32);
                    }
                    _ => {
                        return Err(WasmCompileError::UnsupportedExpr {
                            message: "indexing a `json.parse` value with a non-String/non-Int \
                                     key is not implemented; use --engine=vm"
                                .into(),
                            span: *span,
                        });
                    }
                }
            }

            // A Range index reads a bound; a Dict index looks the key up.
            if matches!(target_kind, LocalKind::Range) {
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);
                let i_ty = compile_expr(
                    index,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, i_ty, WasmType::I32);
                let (range_get_idx, _, _) = functions["__aipo_range_get"];
                func.instruction(&Instruction::Call(range_get_idx));
                return Ok(WasmType::I64);
            }

            if matches!(target_kind, LocalKind::Dict(..)) {
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);

                let index_kind = infer_expr_kind(index, locals, functions, table_indices, anon_map);
                if matches!(index_kind, LocalKind::String) {
                    let i_ty = compile_expr(
                        index,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, i_ty, WasmType::I32);
                    let (string_hash_idx, _, _) = functions["__aipo_string_hash"];
                    func.instruction(&Instruction::Call(string_hash_idx));
                } else {
                    let i_ty = compile_expr(
                        index,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, i_ty, WasmType::I64);
                }

                let (dict_get_idx, _, _) = functions["__aipo_dict_get"];
                func.instruction(&Instruction::Call(dict_get_idx));
                // A dictionary stores everything in an `i64` slot, but the value's own
                // kind decides how the reader treats it: a List/Dict/String is an
                // `i32` handle, and leaving it as `i64` made the next read take the
                // handle's low half as an index.
                let value_ty = match &target_kind {
                    // An unresolved element kind is a container handle more often than a
                    // scalar here: a `Dict` built by `{}` then filled with lists has no
                    // static element kind, and treating the read as `i64` printed the
                    // handle as a number.
                    LocalKind::Dict(_, value) if matches!(**value, LocalKind::Unknown) => {
                        WasmType::I32
                    }
                    LocalKind::Dict(_, value) => kind_wasm_type(value),
                    _ => WasmType::I64,
                };
                // The slot holds the value's bit pattern, so widening is a
                // reinterpretation (`F64ReinterpretI64`), not a numeric cast:
                // `F64ConvertI64S` read 1.5's bits as a huge integer.
                emit_from_abi(func, value_ty);
                return Ok(value_ty);
            }

            if matches!(target_kind, LocalKind::Bytes) {
                // `bytes[a..b]` yields a view over a byte window; `bytes[i]` reads
                // one byte. Canon treats both as Bytes operations, so the range
                // form must not fall through to the integer index path.
                if let HirExpr::Binary(BinaryOp::Range, start, end, _) = &**index {
                    let t_ty = compile_expr(
                        target,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, t_ty, WasmType::I32);
                    let (bytes_slice_idx, _, _) = functions["__aipo_bytes_slice"];
                    let s_ty = compile_expr(
                        start,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, s_ty, WasmType::I32);
                    let e_ty = compile_expr(
                        end,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, e_ty, WasmType::I32);
                    func.instruction(&Instruction::Call(bytes_slice_idx));
                    return Ok(WasmType::I32);
                }
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);
                let container_slot = locals[&format!("__index_container_{}", call_depth.min(7))].0;
                let index_slot = locals[&format!("__index_value_{}", call_depth.min(7))].0;
                func.instruction(&Instruction::LocalSet(container_slot));
                let i_ty = compile_expr(
                    index,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth + 1,
                )?;
                coerce_type(func, i_ty, WasmType::I32);
                func.instruction(&Instruction::LocalSet(index_slot));
                let (bytes_len_idx, _, _) = functions["__aipo_bytes_len"];
                emit_positional_index(func, container_slot, index_slot, bytes_len_idx);
                func.instruction(&Instruction::LocalSet(index_slot));
                func.instruction(&Instruction::LocalGet(container_slot));
                func.instruction(&Instruction::LocalGet(index_slot));
                let (bytes_get_idx, _, _) = functions["__aipo_bytes_get"];
                func.instruction(&Instruction::Call(bytes_get_idx));
                return Ok(WasmType::I64);
            }

            // A `String` indexed by a code point yields a one-character string, and
            // a range yields a substring. Both are value operations on the pool.
            if matches!(target_kind, LocalKind::String) {
                let is_range = matches!(&**index, HirExpr::Binary(BinaryOp::Range, ..));
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);
                if let HirExpr::Binary(BinaryOp::Range, start, end, _) = &**index {
                    let (str_slice_idx, _, _) = functions["__aipo_str_slice"];
                    let s_ty = compile_expr(
                        start,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    coerce_type(func, s_ty, WasmType::I32);
                    let e_ty = compile_expr(
                        end,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth,
                    )?;
                    // An omitted end bound is the largest safe integer, which does
                    // not fit `i32`; saturate so the helper clamps to the length.
                    coerce_type(func, e_ty, WasmType::I64);
                    let bound_temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(bound_temp));
                    func.instruction(&Instruction::LocalGet(bound_temp));
                    func.instruction(&Instruction::I64Const(i64::from(i32::MAX)));
                    func.instruction(&Instruction::I64GtS);
                    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                    func.instruction(&Instruction::I32Const(i32::MAX));
                    func.instruction(&Instruction::Else);
                    func.instruction(&Instruction::LocalGet(bound_temp));
                    func.instruction(&Instruction::I32WrapI64);
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::Call(str_slice_idx));
                } else {
                    let (str_char_idx, _, _) = functions["__aipo_str_char"];
                    let container_slot =
                        locals[&format!("__index_container_{}", call_depth.min(7))].0;
                    let index_slot = locals[&format!("__index_value_{}", call_depth.min(7))].0;
                    func.instruction(&Instruction::LocalSet(container_slot));
                    let i_ty = compile_expr(
                        index,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth,
                        call_depth + 1,
                    )?;
                    coerce_type(func, i_ty, WasmType::I32);
                    func.instruction(&Instruction::LocalSet(index_slot));
                    let (str_len_idx, _, _) = functions["__aipo_str_len"];
                    emit_positional_index(func, container_slot, index_slot, str_len_idx);
                    func.instruction(&Instruction::LocalSet(index_slot));
                    func.instruction(&Instruction::LocalGet(container_slot));
                    func.instruction(&Instruction::LocalGet(index_slot));
                    func.instruction(&Instruction::Call(str_char_idx));
                }
                let _ = is_range;
                return Ok(WasmType::I32);
            }

            // A `List` sliced by a range yields a new list. Falling through to the
            // integer index path would read `list_get(list, <range pointer>)` and
            // trap, so the range form is handled before the element read.
            if matches!(target_kind, LocalKind::List(_))
                && let HirExpr::Binary(BinaryOp::Range, start, end, _) = &**index
            {
                let t_ty = compile_expr(
                    target,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, t_ty, WasmType::I32);
                let (list_slice_idx, _, _) = functions["__aipo_list_slice"];
                let s_ty = compile_expr(
                    start,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                coerce_type(func, s_ty, WasmType::I32);
                let e_ty = compile_expr(
                    end,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth,
                )?;
                // An omitted end bound is the largest safe integer, which does not
                // fit `i32`: saturate so the slice helper clamps to the length
                // instead of reading a wrapped negative index.
                coerce_type(func, e_ty, WasmType::I64);
                let bound_temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                func.instruction(&Instruction::LocalSet(bound_temp));
                func.instruction(&Instruction::LocalGet(bound_temp));
                func.instruction(&Instruction::I64Const(i64::from(i32::MAX)));
                func.instruction(&Instruction::I64GtS);
                func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                func.instruction(&Instruction::I32Const(i32::MAX));
                func.instruction(&Instruction::Else);
                func.instruction(&Instruction::LocalGet(bound_temp));
                func.instruction(&Instruction::I32WrapI64);
                func.instruction(&Instruction::End);
                func.instruction(&Instruction::Call(list_slice_idx));
                return Ok(WasmType::I32);
            }

            let _ = span;
            let t_ty = compile_expr(
                target,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth,
            )?;
            coerce_type(func, t_ty, WasmType::I32);
            let container_slot = locals[&format!("__index_container_{}", call_depth.min(7))].0;
            let index_slot = locals[&format!("__index_value_{}", call_depth.min(7))].0;
            func.instruction(&Instruction::LocalSet(container_slot));
            let i_ty = compile_expr(
                index,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth + 1,
            )?;
            coerce_type(func, i_ty, WasmType::I32);
            func.instruction(&Instruction::LocalSet(index_slot));
            let (list_len_idx, _, _) = functions["__aipo_list_len"];
            emit_positional_index(func, container_slot, index_slot, list_len_idx);
            func.instruction(&Instruction::LocalSet(index_slot));
            func.instruction(&Instruction::LocalGet(container_slot));
            func.instruction(&Instruction::LocalGet(index_slot));
            let (list_get_idx, _, _) = functions["__aipo_list_get"];
            func.instruction(&Instruction::Call(list_get_idx));
            // An element keeps its own representation. A list of dictionaries stores
            // an `i32` handle in an `i64` slot, and leaving the read as `i64` made the
            // next index take the handle's low half as a position.
            let element_ty = match &target_kind {
                LocalKind::List(element) => kind_wasm_type(element),
                _ => WasmType::I64,
            };
            emit_from_abi(func, element_ty);
            Ok(element_ty)
        }
        HirExpr::Try(inner, _) => {
            // `expr?` reads the operand once, then propagates a pending failure to
            // the nearest handler. The staging local must match the operand's own
            // representation: storing an `i64` in an `i32` scratch produces a module
            // the validator rejects.
            let produced = infer_expr_type(inner, locals, functions, structs, table_indices)?;
            if produced == WasmType::F64 {
                // A float result is staged by its bits so a single `i64` slot serves
                // every representation.
                let temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
                let inner_ty = compile_expr(
                    inner,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth + 1,
                )?;
                coerce_type(func, inner_ty, WasmType::F64);
                func.instruction(&Instruction::I64ReinterpretF64);
                func.instruction(&Instruction::LocalSet(temp));
                emit_failure_check(
                    func,
                    control_stack,
                    async_helpers.fail_globals,
                    async_helpers.function_return,
                );
                func.instruction(&Instruction::LocalGet(temp));
                func.instruction(&Instruction::F64ReinterpretI64);
                return Ok(WasmType::F64);
            }
            let temp = locals[&format!("__i64_temp_{}", call_depth.min(7))].0;
            let inner_ty = compile_expr(
                inner,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth + 1,
            )?;
            emit_to_abi(func, inner_ty);
            func.instruction(&Instruction::LocalSet(temp));
            emit_failure_check(
                func,
                control_stack,
                async_helpers.fail_globals,
                async_helpers.function_return,
            );
            func.instruction(&Instruction::LocalGet(temp));
            Ok(WasmType::I64)
        }
        HirExpr::QuestionDot(base, member, _) => {
            // `a?.f` reads `f` when `a` is present and yields `none` otherwise. The
            // result keeps the field's own storage type: wrapping a String field up to
            // `i64` made the printer treat its pointer as an integer.
            let base_temp_name = format!("__call_temp_{}", call_depth.min(7));
            let base_temp = locals[&base_temp_name].0;
            let base_ty = compile_expr(
                base,
                func,
                locals,
                functions,
                control_stack,
                structs,
                static_strings,
                table_indices,
                anon_map,
                indirect_sigs,
                alloc_func_idx,
                async_helpers,
                struct_depth,
                call_depth + 1,
            )?;
            coerce_type(func, base_ty, WasmType::I32);
            func.instruction(&Instruction::LocalSet(base_temp));

            let base_kind = infer_expr_kind(base, locals, functions, table_indices, anon_map);
            let field_info = match base_kind {
                LocalKind::Struct(ref s_name) => structs
                    .get(s_name)
                    .and_then(|s| s.fields.get(member).copied()),
                _ => structs.values().find_map(|s| s.fields.get(member).copied()),
            };
            let field_ty = field_info.map_or(WasmType::I64, |(_, ty)| ty);

            // The absent case yields the `none` sentinel, not a zero: a String field
            // would otherwise print as an empty string and an Int as `0`, while every
            // other backend reports `none`.
            let none_ptr = static_strings.get("none").copied().unwrap_or_default();
            func.instruction(&Instruction::LocalGet(base_temp));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Result(field_ty.into())));
            match field_ty {
                WasmType::I32 => {
                    func.instruction(&Instruction::I32Const(none_ptr));
                }
                WasmType::F64 => {
                    func.instruction(&Instruction::F64Const(0.0.into()));
                }
                WasmType::I64 => {
                    func.instruction(&Instruction::I64Const(0));
                }
            }
            func.instruction(&Instruction::Else);

            if let Some((field_offset, _)) = field_info {
                func.instruction(&Instruction::LocalGet(base_temp));
                match field_ty {
                    WasmType::I32 => {
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: field_offset as u64,
                            align: 2,
                            memory_index: 0,
                        }));
                    }
                    WasmType::F64 => {
                        func.instruction(&Instruction::F64Load(MemArg {
                            offset: field_offset as u64,
                            align: 3,
                            memory_index: 0,
                        }));
                    }
                    WasmType::I64 => {
                        func.instruction(&Instruction::I64Load(MemArg {
                            offset: field_offset as u64,
                            align: 3,
                            memory_index: 0,
                        }));
                    }
                }
            } else {
                match field_ty {
                    WasmType::I32 => {
                        func.instruction(&Instruction::I32Const(none_ptr));
                    }
                    WasmType::F64 => {
                        func.instruction(&Instruction::F64Const(0.0.into()));
                    }
                    WasmType::I64 => {
                        func.instruction(&Instruction::I64Const(0));
                    }
                }
            }
            func.instruction(&Instruction::End);
            Ok(field_ty)
        }
        HirExpr::With(base, updates, span) => {
            let base_kind = infer_expr_kind(base, locals, functions, table_indices, anon_map);
            let s_name = match base_kind {
                LocalKind::Struct(ref name) => Some(name.clone()),
                _ => None,
            };
            let struct_layout = if let Some(ref name) = s_name {
                structs.get(name).cloned()
            } else {
                structs
                    .values()
                    .find(|layout| updates.iter().all(|(f, _)| layout.fields.contains_key(f)))
                    .cloned()
            };

            if let Some(struct_layout) = struct_layout {
                // A `fixed` field belongs to the type's identity, so `with` may not
                // replace it. The VM raises the same fault at this boundary.
                if let Some(field) = updates
                    .iter()
                    .map(|(name, _)| name)
                    .find(|name| struct_layout.fixed.contains(*name))
                {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: format!("cannot replace fixed field `{field}` through `with`"),
                        span: *span,
                    });
                }
                let base_temp_name = format!("__call_temp_{}", call_depth.min(7));
                let base_temp = locals[&base_temp_name].0;
                let target_temp_name = format!("__struct_temp_{}", struct_depth.min(7));
                let target_temp = locals[&target_temp_name].0;

                let base_ty = compile_expr(
                    base,
                    func,
                    locals,
                    functions,
                    control_stack,
                    structs,
                    static_strings,
                    table_indices,
                    anon_map,
                    indirect_sigs,
                    alloc_func_idx,
                    async_helpers,
                    struct_depth,
                    call_depth + 1,
                )?;
                coerce_type(func, base_ty, WasmType::I32);
                func.instruction(&Instruction::LocalSet(base_temp));

                func.instruction(&Instruction::I32Const(struct_layout.size as i32));
                func.instruction(&Instruction::Call(alloc_func_idx));
                func.instruction(&Instruction::LocalSet(target_temp));

                let num_words = struct_layout.size.div_ceil(8);
                for word in 0..num_words {
                    let offset = (word * 8) as u64;
                    func.instruction(&Instruction::LocalGet(target_temp));
                    func.instruction(&Instruction::LocalGet(base_temp));
                    func.instruction(&Instruction::I64Load(MemArg {
                        offset,
                        align: 3,
                        memory_index: 0,
                    }));
                    func.instruction(&Instruction::I64Store(MemArg {
                        offset,
                        align: 3,
                        memory_index: 0,
                    }));
                }

                for (field_name, field_expr) in updates {
                    let (field_offset, field_ty) = struct_layout
                        .fields
                        .get(field_name)
                        .copied()
                        .unwrap_or((0, WasmType::I64));

                    func.instruction(&Instruction::LocalGet(target_temp));
                    let val_ty = compile_expr(
                        field_expr,
                        func,
                        locals,
                        functions,
                        control_stack,
                        structs,
                        static_strings,
                        table_indices,
                        anon_map,
                        indirect_sigs,
                        alloc_func_idx,
                        async_helpers,
                        struct_depth + 1,
                        call_depth,
                    )?;
                    coerce_type(func, val_ty, field_ty);

                    match field_ty {
                        WasmType::F64 => {
                            func.instruction(&Instruction::F64Store(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                        WasmType::I32 => {
                            func.instruction(&Instruction::I32Store(MemArg {
                                offset: field_offset as u64,
                                align: 2,
                                memory_index: 0,
                            }));
                        }
                        _ => {
                            func.instruction(&Instruction::I64Store(MemArg {
                                offset: field_offset as u64,
                                align: 3,
                                memory_index: 0,
                            }));
                        }
                    }
                }

                func.instruction(&Instruction::LocalGet(target_temp));
                Ok(WasmType::I32)
            } else {
                Err(WasmCompileError::UnsupportedExpr {
                    message: "cannot determine struct layout for `with` expression".to_string(),
                    span: *span,
                })
            }
        }
    }
}

/// Emits an arithmetic binary operation on top of stack.
fn emit_binary_op(
    func: &mut Function,
    op: BinaryOp,
    target_ty: WasmType,
    expr_ty: WasmType,
    span: SourceSpan,
) -> Result<(), WasmCompileError> {
    coerce_type(func, expr_ty, target_ty);
    match (op, target_ty) {
        (BinaryOp::Add, WasmType::F64) => func.instruction(&Instruction::F64Add),
        (BinaryOp::Add, _) => func.instruction(&Instruction::I64Add),
        (BinaryOp::Sub, WasmType::F64) => func.instruction(&Instruction::F64Sub),
        (BinaryOp::Sub, _) => func.instruction(&Instruction::I64Sub),
        (BinaryOp::Mul, WasmType::F64) => func.instruction(&Instruction::F64Mul),
        (BinaryOp::Mul, _) => func.instruction(&Instruction::I64Mul),
        (BinaryOp::IntDiv, _) => func.instruction(&Instruction::I64DivS),
        (BinaryOp::Div, _) => func.instruction(&Instruction::F64Div),
        (BinaryOp::Mod, _) => func.instruction(&Instruction::I64RemS),
        _ => {
            return Err(WasmCompileError::UnsupportedExpr {
                message: format!("compound assignment with `{op:?}` not supported"),
                span,
            });
        }
    };
    Ok(())
}

/// Emits `left and right` / `left or right` with short-circuit semantics.
///
/// The right operand is only evaluated when the result depends on it:
/// - `and` evaluates `right` only when `left` is true.
/// - `or` evaluates `right` only when `left` is false.
///
/// The result is a normalized `i32` boolean (0 or 1).
#[allow(clippy::too_many_arguments)]
fn compile_logical_short_circuit(
    left: &HirExpr,
    right: &HirExpr,
    func: &mut Function,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    control_stack: &mut Vec<ControlFrame>,
    structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    table_indices: &HashMap<String, u32>,
    anon_map: &HashMap<SourceSpan, String>,
    indirect_sigs: &HashMap<usize, u32>,
    alloc_func_idx: u32,
    async_helpers: AsyncHelpers,
    struct_depth: usize,
    call_depth: usize,
    is_or: bool,
) -> Result<(), WasmCompileError> {
    // Evaluate the left operand, normalized to 0/1.
    let l_ty = compile_expr(
        left,
        func,
        locals,
        functions,
        control_stack,
        structs,
        static_strings,
        table_indices,
        anon_map,
        indirect_sigs,
        alloc_func_idx,
        async_helpers,
        struct_depth,
        call_depth,
    )?;
    coerce_to_bool(func, l_ty);

    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    if is_or {
        func.instruction(&Instruction::I32Const(1));
        func.instruction(&Instruction::Else);
        let r_ty = compile_expr(
            right,
            func,
            locals,
            functions,
            control_stack,
            structs,
            static_strings,
            table_indices,
            anon_map,
            indirect_sigs,
            alloc_func_idx,
            async_helpers,
            struct_depth,
            call_depth,
        )?;
        coerce_to_bool(func, r_ty);
    } else {
        let r_ty = compile_expr(
            right,
            func,
            locals,
            functions,
            control_stack,
            structs,
            static_strings,
            table_indices,
            anon_map,
            indirect_sigs,
            alloc_func_idx,
            async_helpers,
            struct_depth,
            call_depth,
        )?;
        coerce_to_bool(func, r_ty);
        func.instruction(&Instruction::Else);
        func.instruction(&Instruction::I32Const(0));
    }
    func.instruction(&Instruction::End);
    Ok(())
}

/// Emits a statement-boundary failure check.
///
/// When the failure status global is non-zero the function either branches to
/// the nearest enclosing `attempt` handler, or - when there is none - returns
/// immediately with a zero-valued dummy of the expected return type. This
/// mirrors the stack VM's `CheckFailure` opcode together with its handler stack.
/// Emits the statement-boundary failure guard when the statement can raise.
///
/// A branch that stores a value and leaves early (`continue`) must call this
/// itself: the module-binding and captured-cell paths do, so a failure raised by
/// the initializer unwinds before the next statement observes a zero placeholder.
fn emit_stmt_failure_check(
    func: &mut Function,
    control_stack: &[ControlFrame],
    fail_globals: FailureGlobals,
    return_type: Option<WasmType>,
    stmt: &HirStmt,
) {
    if stmt_may_fail(stmt) {
        emit_failure_check(func, control_stack, fail_globals, return_type);
    }
}

fn emit_failure_check(
    func: &mut Function,
    control_stack: &[ControlFrame],
    fail_globals: FailureGlobals,
    return_type: Option<WasmType>,
) {
    func.instruction(&Instruction::GlobalGet(fail_globals.status_idx));
    func.instruction(&Instruction::If(BlockType::Empty));

    if let Some(depth) = control_stack
        .iter()
        .rev()
        .position(|frame| *frame == ControlFrame::AttemptHandler)
    {
        // A pending failure unwinds to the nearest `attempt` handler block.
        //
        // The `If` emitted just above is itself a nesting level that
        // `control_stack` does not track, so the handler sits one frame further
        // out than its index suggests. Branching to `depth` alone would target
        // this very `If` and fall straight through to the next statement.
        func.instruction(&Instruction::Br(depth as u32 + 1));
    } else {
        match return_type {
            Some(WasmType::I64) => {
                func.instruction(&Instruction::I64Const(0));
            }
            Some(WasmType::I32) => {
                func.instruction(&Instruction::I32Const(0));
            }
            Some(WasmType::F64) => {
                func.instruction(&Instruction::F64Const(0.0.into()));
            }
            None => {}
        }
        func.instruction(&Instruction::Return);
    }
    func.instruction(&Instruction::End);
}

/// Coerces a value on top of the Wasm stack to boolean `i32` (0 or 1).
fn coerce_to_bool(func: &mut Function, ty: WasmType) {
    match ty {
        WasmType::I32 => {}
        WasmType::I64 => {
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::I64Ne);
        }
        WasmType::F64 => {
            func.instruction(&Instruction::F64Const(0.0.into()));
            func.instruction(&Instruction::F64Ne);
        }
    }
}

/// Emits a node allocation `[tag][payload]`; payload is in `payload_local`.
fn emit_json_node(
    func: &mut Function,
    alloc_func_idx: u32,
    tag: i32,
    payload_local: u32,
    node_local: u32,
) {
    func.instruction(&Instruction::I32Const(16));
    func.instruction(&Instruction::Call(alloc_func_idx));
    func.instruction(&Instruction::LocalSet(node_local));
    func.instruction(&Instruction::LocalGet(node_local));
    func.instruction(&Instruction::I32Const(tag));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::LocalGet(node_local));
    func.instruction(&Instruction::LocalGet(payload_local));
    func.instruction(&Instruction::I64Store(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::LocalGet(node_local));
}

/// Converts the value on the stack into a JSON node (see `crate::json`).
/// `from_slot` marks container element loads, whose i64 slot carries the
/// value. On a serialization failure the node is 0 and the failure globals
/// hold canon's message. `active_set`/`active_depth` are the cycle guard:
/// container pointers on the current conversion path.
#[allow(clippy::too_many_arguments)]
fn emit_convert_json(
    func: &mut Function,
    kind: &LocalKind,
    from_slot: bool,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    _structs: &HashMap<String, StructLayout>,
    static_strings: &HashMap<String, i32>,
    alloc_func_idx: u32,
    fail_globals: FailureGlobals,
    span: SourceSpan,
    none_node_ptr: i32,
    active_set: u32,
    active_depth: u32,
    lvl: usize,
) -> Result<(), WasmCompileError> {
    fn unwrap(kind: &LocalKind) -> &LocalKind {
        match kind {
            LocalKind::Cell(_, inner) | LocalKind::Nullable(inner) => unwrap(inner),
            other => other,
        }
    }
    let kind = unwrap(kind);
    let slot = |off: usize| locals[&format!("__i32_temp_{}", (lvl * 3 + off).min(7))].0;
    let slot64 = |off: usize| locals[&format!("__i64_temp_{}", (lvl * 3 + off).min(7))].0;
    let (concat_idx, _, _) = functions["__aipo_str_concat"];
    let str_ptr = |text: &str| static_strings.get(text).copied().unwrap_or_default();
    let fail_msg = |func: &mut Function, parts: &[i32]| {
        let msg_temp = slot(2);
        func.instruction(&Instruction::I32Const(parts[0]));
        for part in &parts[1..] {
            func.instruction(&Instruction::I32Const(*part));
            func.instruction(&Instruction::Call(concat_idx));
        }
        func.instruction(&Instruction::LocalSet(msg_temp));
        func.instruction(&Instruction::LocalGet(msg_temp));
        func.instruction(&Instruction::GlobalSet(fail_globals.message_idx));
        func.instruction(&Instruction::I32Const(1));
        func.instruction(&Instruction::GlobalSet(fail_globals.status_idx));
        func.instruction(&Instruction::I32Const(0));
    };

    match kind {
        LocalKind::None => {
            func.instruction(&Instruction::Drop);
            func.instruction(&Instruction::I32Const(none_node_ptr));
        }
        LocalKind::Bool => {
            if from_slot {
                func.instruction(&Instruction::I32WrapI64);
            }
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 1, slot64(0), slot(1));
        }
        LocalKind::Int => {
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 2, slot64(0), slot(1));
        }
        LocalKind::Float => {
            if !from_slot {
                func.instruction(&Instruction::I64ReinterpretF64);
            }
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 3, slot64(0), slot(1));
        }
        LocalKind::String => {
            if from_slot {
                func.instruction(&Instruction::I32WrapI64);
            }
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 4, slot64(0), slot(1));
        }
        LocalKind::Bytes | LocalKind::Fn(_) | LocalKind::Task | LocalKind::Range => {
            func.instruction(&Instruction::Drop);
            let label = kind_label(kind);
            fail_msg(
                func,
                &[
                    str_ptr(crate::json::STRINGIFY_PREFIX),
                    str_ptr(label),
                    str_ptr(crate::json::NOT_SERIALIZABLE_SUFFIX),
                ],
            );
        }
        LocalKind::List(element) => {
            if from_slot {
                func.instruction(&Instruction::I32WrapI64);
            }
            func.instruction(&Instruction::LocalSet(slot(0)));
            // Cycle scan over the active set.
            i32c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot(2)));
            i64c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Block(BlockType::Empty));
            func.instruction(&Instruction::Loop(BlockType::Empty));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64GeS);
            func.instruction(&Instruction::BrIf(1));
            func.instruction(&Instruction::GlobalGet(active_set));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::I64Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            func.instruction(&Instruction::I32Const(1));
            func.instruction(&Instruction::LocalSet(slot(2)));
            // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
            func.instruction(&Instruction::Br(2));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Br(0));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
            fail_msg(
                func,
                &[
                    str_ptr(crate::json::STRINGIFY_PREFIX),
                    str_ptr(crate::json::CYCLE_MESSAGE),
                ],
            );
            func.instruction(&Instruction::Else);
            func.instruction(&Instruction::GlobalGet(active_set));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::I64Store(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::GlobalSet(active_depth));
            func.instruction(&Instruction::I32Const(0));
            let (list_new_idx, _, _) = functions["__aipo_list_new"];
            func.instruction(&Instruction::Call(list_new_idx));
            func.instruction(&Instruction::LocalSet(slot(1)));
            i32c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot(2)));
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::LocalSet(slot64(1)));
            func.instruction(&Instruction::LocalGet(slot(0)));
            let (list_len_idx, _, _) = functions["__aipo_list_len"];
            func.instruction(&Instruction::Call(list_len_idx));
            func.instruction(&Instruction::LocalSet(slot64(0)));
            func.instruction(&Instruction::Block(BlockType::Empty));
            func.instruction(&Instruction::Loop(BlockType::Empty));
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::LocalGet(slot64(0)));
            func.instruction(&Instruction::I64GeS);
            func.instruction(&Instruction::BrIf(1));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::BrIf(1));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I32WrapI64);
            let (list_get_idx, _, _) = functions["__aipo_list_get"];
            func.instruction(&Instruction::Call(list_get_idx));
            emit_convert_json(
                func,
                element,
                true,
                locals,
                functions,
                _structs,
                static_strings,
                alloc_func_idx,
                fail_globals,
                span,
                none_node_ptr,
                active_set,
                active_depth,
                lvl + 1,
            )?;
            func.instruction(&Instruction::LocalSet(slot(2)));
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Empty));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Br(1));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot(1)));
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::I64ExtendI32U);
            let (list_add_idx, _, _) = functions["__aipo_list_add"];
            func.instruction(&Instruction::Call(list_add_idx));
            func.instruction(&Instruction::Drop);
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::LocalSet(slot64(1)));
            func.instruction(&Instruction::Br(0));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Sub);
            func.instruction(&Instruction::GlobalSet(active_depth));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
            func.instruction(&Instruction::I32Const(0));
            func.instruction(&Instruction::Else);
            func.instruction(&Instruction::LocalGet(slot(1)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 5, slot64(0), slot(1));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
        }
        LocalKind::Dict(key_kind, value_kind) => {
            if !matches!(unwrap(key_kind), LocalKind::String) {
                if matches!(unwrap(key_kind), LocalKind::Unknown) {
                    return Err(WasmCompileError::UnsupportedExpr {
                        message: "`json.stringify` of a dictionary with unknown key kind; \
                                 use --engine=vm"
                            .into(),
                        span,
                    });
                }
                func.instruction(&Instruction::Drop);
                let label = kind_label(unwrap(key_kind));
                fail_msg(
                    func,
                    &[
                        str_ptr(crate::json::STRINGIFY_PREFIX),
                        str_ptr(crate::json::KEYS_PREFIX),
                        str_ptr(label),
                    ],
                );
                return Ok(());
            }
            if from_slot {
                func.instruction(&Instruction::I32WrapI64);
            }
            func.instruction(&Instruction::LocalSet(slot(0)));
            i32c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot(2)));
            i64c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Block(BlockType::Empty));
            func.instruction(&Instruction::Loop(BlockType::Empty));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64GeS);
            func.instruction(&Instruction::BrIf(1));
            func.instruction(&Instruction::GlobalGet(active_set));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::I64Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            func.instruction(&Instruction::I32Const(1));
            func.instruction(&Instruction::LocalSet(slot(2)));
            // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
            func.instruction(&Instruction::Br(2));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Br(0));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
            fail_msg(
                func,
                &[
                    str_ptr(crate::json::STRINGIFY_PREFIX),
                    str_ptr(crate::json::CYCLE_MESSAGE),
                ],
            );
            func.instruction(&Instruction::Else);
            func.instruction(&Instruction::GlobalGet(active_set));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::I64Store(MemArg {
                offset: 0,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::GlobalSet(active_depth));
            func.instruction(&Instruction::I32Const(0));
            let (dict_new_idx, _, _) = functions["__aipo_dict_new"];
            func.instruction(&Instruction::Call(dict_new_idx));
            func.instruction(&Instruction::LocalSet(slot(1)));
            i32c_local(func, 0);
            func.instruction(&Instruction::LocalSet(slot(2)));
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::LocalSet(slot64(1)));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I32Load(MemArg {
                offset: 0,
                align: 2,
                memory_index: 0,
            }));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::LocalSet(slot64(0)));
            func.instruction(&Instruction::Block(BlockType::Empty));
            func.instruction(&Instruction::Loop(BlockType::Empty));
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::LocalGet(slot64(0)));
            func.instruction(&Instruction::I64GeS);
            func.instruction(&Instruction::BrIf(1));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::BrIf(1));
            // Key at entry+8, value slot at entry+16; value converts first.
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(24));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 16,
                align: 3,
                memory_index: 0,
            }));
            emit_convert_json(
                func,
                value_kind,
                true,
                locals,
                functions,
                _structs,
                static_strings,
                alloc_func_idx,
                fail_globals,
                span,
                none_node_ptr,
                active_set,
                active_depth,
                lvl + 1,
            )?;
            func.instruction(&Instruction::LocalSet(slot(2)));
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::I32Eqz);
            func.instruction(&Instruction::If(BlockType::Empty));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::LocalSet(slot64(2)));
            func.instruction(&Instruction::Br(1));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::LocalGet(slot(1)));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(24));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 8,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::Call(functions["__aipo_string_hash"].0));
            func.instruction(&Instruction::LocalGet(slot(0)));
            func.instruction(&Instruction::I32Const(8));
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::I32Const(24));
            func.instruction(&Instruction::I32Mul);
            func.instruction(&Instruction::I32Add);
            func.instruction(&Instruction::I64Load(MemArg {
                offset: 8,
                align: 3,
                memory_index: 0,
            }));
            func.instruction(&Instruction::LocalGet(slot(2)));
            func.instruction(&Instruction::I64ExtendI32U);
            let (dict_set_idx, _, _) = functions["__aipo_dict_set"];
            func.instruction(&Instruction::Call(dict_set_idx));
            func.instruction(&Instruction::Drop);
            func.instruction(&Instruction::LocalGet(slot64(1)));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Add);
            func.instruction(&Instruction::LocalSet(slot64(1)));
            func.instruction(&Instruction::Br(0));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::GlobalGet(active_depth));
            func.instruction(&Instruction::I64Const(1));
            func.instruction(&Instruction::I64Sub);
            func.instruction(&Instruction::GlobalSet(active_depth));
            func.instruction(&Instruction::LocalGet(slot64(2)));
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
            func.instruction(&Instruction::I32Const(0));
            func.instruction(&Instruction::Else);
            func.instruction(&Instruction::LocalGet(slot(1)));
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::LocalSet(slot64(0)));
            emit_json_node(func, alloc_func_idx, 6, slot64(0), slot(1));
            func.instruction(&Instruction::End);
            func.instruction(&Instruction::End);
        }
        LocalKind::Nullable(_) | LocalKind::Cell(..) => {
            unreachable!("nullable/cell kinds are unwrapped at entry")
        }
        LocalKind::Struct(_) | LocalKind::Json | LocalKind::Unknown => {
            return Err(WasmCompileError::UnsupportedExpr {
                message: "`json.stringify` of this value kind is not implemented; \
                         use --engine=vm"
                    .into(),
                span,
            });
        }
    }
    Ok(())
}

fn i32c_local(func: &mut Function, value: i32) {
    func.instruction(&Instruction::I32Const(value));
}

fn i64c_local(func: &mut Function, value: i64) {
    func.instruction(&Instruction::I64Const(value));
}

/// Pushes a rendering of the `f64` local `bound` for the `math.clamp` failure.
///
/// Canon formats the bounds with Rust's `f64` display, which prints an
/// integral float as plain digits (`3`, not `3.0`); the integer path keeps that
/// exact, and the float path covers the fractional case.
fn emit_clamp_bound_str(func: &mut Function, bound: u32, int_idx: u32, float_idx: u32) {
    func.instruction(&Instruction::LocalGet(bound));
    func.instruction(&Instruction::LocalGet(bound));
    func.instruction(&Instruction::F64Trunc);
    func.instruction(&Instruction::F64Eq);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    func.instruction(&Instruction::LocalGet(bound));
    func.instruction(&Instruction::I64TruncF64S);
    func.instruction(&Instruction::Call(int_idx));
    func.instruction(&Instruction::Else);
    func.instruction(&Instruction::LocalGet(bound));
    func.instruction(&Instruction::Call(float_idx));
    func.instruction(&Instruction::End);
}

/// Coerces a value on top of the Wasm stack from `from` type to `to` type.
/// Widens a value to the uniform closure ABI, which carries every argument and
/// result as `i64`.
///
/// An `f64` travels as its bit pattern: converting it numerically would round a
/// fractional argument on the way in and again on the way out.
fn emit_to_abi(func: &mut Function, from: WasmType) {
    match from {
        WasmType::I32 => {
            func.instruction(&Instruction::I64ExtendI32U);
        }
        WasmType::F64 => {
            func.instruction(&Instruction::I64ReinterpretF64);
        }
        WasmType::I64 => {}
    }
}

/// Narrows a uniform-ABI `i64` back to a value's own representation.
fn emit_from_abi(func: &mut Function, to: WasmType) {
    match to {
        WasmType::I32 => {
            func.instruction(&Instruction::I32WrapI64);
        }
        WasmType::F64 => {
            func.instruction(&Instruction::F64ReinterpretI64);
        }
        WasmType::I64 => {}
    }
}

/// Builds the uniform-ABI entry the function table holds for `target`.
///
/// The table is shared by closures, list callbacks and task bodies, and every
/// caller reads it through the `(i64, ...) -> i64` signature. Narrowing and
/// widening happen here, once, so a call site never has to know the callee's
/// real representation.
fn build_uniform_adapter_function(
    target: u32,
    param_types: &[WasmType],
    return_type: Option<WasmType>,
) -> Function {
    let mut func = Function::new([]);
    for (index, ty) in param_types.iter().enumerate() {
        func.instruction(&Instruction::LocalGet(index as u32));
        emit_from_abi(&mut func, *ty);
    }
    func.instruction(&Instruction::Call(target));
    match return_type {
        Some(ty) => emit_to_abi(&mut func, ty),
        None => {
            func.instruction(&Instruction::I64Const(0));
        }
    };
    func.instruction(&Instruction::End);
    func
}

fn coerce_type(func: &mut Function, from: WasmType, to: WasmType) {
    if from == to {
        return;
    }
    match (from, to) {
        (WasmType::I64, WasmType::F64) => {
            func.instruction(&Instruction::F64ConvertI64S);
        }
        (WasmType::I32, WasmType::I64) => {
            func.instruction(&Instruction::I64ExtendI32U);
        }
        (WasmType::I32, WasmType::F64) => {
            func.instruction(&Instruction::F64ConvertI32S);
        }
        (WasmType::I64, WasmType::I32) => {
            func.instruction(&Instruction::I32WrapI64);
        }
        (WasmType::F64, WasmType::I64) => {
            func.instruction(&Instruction::I64TruncF64S);
        }
        (WasmType::F64, WasmType::I32) => {
            func.instruction(&Instruction::I32TruncF64S);
        }
        (WasmType::I32, WasmType::I32)
        | (WasmType::I64, WasmType::I64)
        | (WasmType::F64, WasmType::F64) => {}
    }
}

/// Returns `true` when evaluating a statement can leave a `Failure` pending.
///
/// The check mirrors the stack VM's `CheckFailure`, which fires at every
/// statement boundary. Keeping it conservative (any call may fail) preserves
/// semantics; the emitted guard is only two instructions, so the cost is
/// confined to statements that can actually raise.
fn stmt_may_fail(stmt: &HirStmt) -> bool {
    match stmt {
        HirStmt::Fail(..) => true,
        HirStmt::Attempt(..) => false,
        HirStmt::Let(_, expr, _) | HirStmt::Var(_, expr, _) => expr_may_fail(expr),
        HirStmt::Return(Some(expr), _) => expr_may_fail(expr),
        HirStmt::Return(None, _) => false,
        HirStmt::Assign(_, expr, _) => expr_may_fail(expr),
        HirStmt::Expr(expr) => expr_may_fail(expr),
        HirStmt::CompoundAssign(..) => true,
        HirStmt::If(if_stmt) => {
            expr_may_fail(&if_stmt.condition)
                || stmts_may_fail(&if_stmt.then_branch)
                || if_stmt
                    .elif_branches
                    .iter()
                    .any(|(cond, body)| expr_may_fail(cond) || stmts_may_fail(body))
                || if_stmt
                    .else_branch
                    .as_ref()
                    .is_some_and(|body| stmts_may_fail(body))
        }
        HirStmt::Match(match_stmt) => {
            expr_may_fail(&match_stmt.target)
                || match_stmt.when_arms.iter().any(|arm| {
                    arm.patterns.iter().any(|p| match p {
                        aipo_hir::HirMatchPattern::Value(e) => expr_may_fail(e),
                        aipo_hir::HirMatchPattern::Destructure(_) => true,
                        aipo_hir::HirMatchPattern::Variant { .. } => true,
                    }) || arm.guard.as_ref().map(expr_may_fail).unwrap_or(false)
                        || stmts_may_fail(&arm.body)
                })
                || match_stmt
                    .else_arm
                    .as_ref()
                    .is_some_and(|body| stmts_may_fail(body))
        }
        HirStmt::While(cond, body, _) => expr_may_fail(cond) || stmts_may_fail(body),
        HirStmt::Loop(body, _) | HirStmt::AwaitDo(body, _) => stmts_may_fail(body),
        HirStmt::Repeat(count, _, body, _) => expr_may_fail(count) || stmts_may_fail(body),
        HirStmt::Each(_, iterable, body, _) => expr_may_fail(iterable) || stmts_may_fail(body),
        HirStmt::Break(_) | HirStmt::Continue(_) => false,
        HirStmt::FnDecl(decl) => {
            stmts_may_fail(&decl.body) || decl.params.iter().any(|p| p.default.is_some())
        }
    }
}

/// Returns `true` when any statement in the slice can leave a `Failure` pending.
fn stmts_may_fail(stmts: &[HirStmt]) -> bool {
    stmts.iter().any(stmt_may_fail)
}

/// Returns `true` when evaluating an expression can leave a `Failure` pending.
fn expr_may_fail(expr: &HirExpr) -> bool {
    match expr {
        // `or_else` consumes a failure itself, so it only propagates when its
        // fallback can raise.
        HirExpr::OrElse(_, fallback, _) => expr_may_fail(fallback),
        HirExpr::Call(callee, args, _) => {
            // Calls into the module may reach `fail`; the runtime helpers and
            // the primitive conversions below are pure and never raise.
            let is_pure_builtin = matches!(&**callee, HirExpr::Identifier(name, _)
                if name == "String"
                    || name.starts_with("__aipo_")
                    || name == "int"
                    || name == "float"
                    || name == "bool"
                    || name == "str"
                    || name == "len");
            // A `math` helper answers a number and never raises (except `clamp`
            // with inverted bounds, which is checked separately).
            let is_pure_module = matches!(&**callee, HirExpr::Dot(receiver, method, _)
                if matches!(&**receiver, HirExpr::Identifier(module, _) if module == "math")
                    && method != "clamp"
                    && method != "sqrt");
            let is_pure_string = matches!(&**callee, HirExpr::Dot(receiver, method, _)
                if matches!(&**receiver, HirExpr::Identifier(module, _) if module == "string")
                    && !matches!(method.as_str(), "to_int"));
            (!is_pure_builtin && !is_pure_module && !is_pure_string)
                || args.iter().any(|a| expr_may_fail(&a.value))
        }
        HirExpr::Await(inner, _) => expr_may_fail(inner),
        HirExpr::Try(..) => true,
        // `with` copies then writes; the write can fault on a `fixed` field, so treat the
        // whole update as failing rather than assuming the base's fields stay writable.
        HirExpr::With(base, _, _) => expr_may_fail(base),
        HirExpr::Literal(..) | HirExpr::Identifier(..) | HirExpr::Fn(..) => false,
        HirExpr::Unary(_, inner, _)
        | HirExpr::Index(inner, _, _)
        | HirExpr::Dot(inner, _, _)
        | HirExpr::QuestionDot(inner, _, _) => expr_may_fail(inner),
        HirExpr::Binary(_, lhs, rhs, _) => expr_may_fail(lhs) || expr_may_fail(rhs),
        HirExpr::List(items, _) => items.iter().any(expr_may_fail),
        HirExpr::Dict(entries, _) => entries
            .iter()
            .any(|(k, v)| expr_may_fail(k) || expr_may_fail(v)),
        HirExpr::Construct(_, fields, _) => fields.iter().any(|(_, v)| expr_may_fail(v)),
        HirExpr::If(cond, then_expr, else_expr, _) => {
            expr_may_fail(cond) || expr_may_fail(then_expr) || expr_may_fail(else_expr)
        }
    }
}

/// Returns `true` when the expression is statically known to evaluate to a `Range`.
///
/// Only the shapes the backend can resolve without runtime type information are
/// recognised: a local initialised from a `..` expression, or a call to
/// `__aipo_range_new`.
fn infer_expr_is_range(
    expr: &HirExpr,
    locals: &HashMap<String, (u32, WasmType, LocalKind)>,
    functions: &FunctionTable,
    _structs: &HashMap<String, StructLayout>,
    table_indices: &HashMap<String, u32>,
) -> bool {
    match expr {
        HirExpr::Binary(BinaryOp::Range, ..) => true,
        HirExpr::Identifier(name, _) => locals
            .get(name)
            .is_some_and(|(_, _, kind)| matches!(kind, LocalKind::Range)),
        HirExpr::If(_, then_expr, else_expr, _) => {
            infer_expr_is_range(then_expr, locals, functions, _structs, table_indices)
                && infer_expr_is_range(else_expr, locals, functions, _structs, table_indices)
        }
        _ => {
            let _ = (functions, table_indices, _structs);
            false
        }
    }
}
