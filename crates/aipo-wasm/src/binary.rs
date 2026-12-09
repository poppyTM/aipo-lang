//! `binary` module helpers: explicit-endian readers/writers, varints, slice.
//!
//! Canon resolves a negative index from the end, faults out-of-bounds access
//! with `AIPO_RT_INDEX_OUT_OF_RANGE`, and answers safe-range violations as a
//! recoverable failure. These builders emit that check sequence once per
//! width/endianness by unrolling the byte composition at build time.

use wasm_encoder::{BlockType, Function, Instruction, MemArg, ValType};

/// `2^53 - 1`: the largest safe integer canon accepts.
const MAX_SAFE: i64 = 9_007_199_254_740_991;

pub(super) const INTEGER_PREFIX: &str = "integer ";
pub(super) const UNSIGNED_PREFIX: &str = "unsigned integer ";
pub(super) const SAFE_SUFFIX: &str = " outside safe range";
pub(super) const VALUE_PREFIX: &str = "value ";
pub(super) const VARINT_PREFIX: &str = "varint value ";
pub(super) const VARINT_EXCEEDS_SUFFIX: &str = " exceeds safe integer range";
pub(super) const VARINT_NEGATIVE_SUFFIX: &str = " must be non-negative";
pub(super) const VARINT_OVERFLOW: &str = "varint overflow: exceeds 64-bit integer";
pub(super) const VARINT_UNEXPECTED_END: &str = "unexpected end of bytes while reading varint";

fn get(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalGet(local));
}

fn set(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalSet(local));
}

fn i32c(func: &mut Function, value: i32) {
    func.instruction(&Instruction::I32Const(value));
}

fn i64c(func: &mut Function, value: i64) {
    func.instruction(&Instruction::I64Const(value));
}

fn trap(func: &mut Function, code: i32) {
    i32c(func, code);
    func.instruction(&Instruction::GlobalSet(crate::runtime::PANIC_GLOBAL));
    func.instruction(&Instruction::Unreachable);
}

/// Resolves a possibly negative index in place: `idx += len` when negative.
fn resolve_index(func: &mut Function, len: u32, idx: u32) {
    get(func, idx);
    i64c(func, 0);
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, idx);
    get(func, len);
    func.instruction(&Instruction::I64Add);
    set(func, idx);
    func.instruction(&Instruction::End);
}

/// Traps with `PANIC_INDEX` when `idx < 0 || idx + size > len`.
fn bounds_trap(func: &mut Function, len: u32, idx: u32, size: i64) {
    get(func, idx);
    i64c(func, 0);
    func.instruction(&Instruction::I64LtS);
    get(func, idx);
    i64c(func, size);
    func.instruction(&Instruction::I64Add);
    get(func, len);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    trap(func, crate::runtime::PANIC_INDEX);
    func.instruction(&Instruction::End);
}

/// Pushes the address of `buf[idx + k]` for payload byte access.
fn byte_addr(func: &mut Function, buf: u32, idx: u32, k: i32) {
    get(func, buf);
    get(func, idx);
    func.instruction(&Instruction::I32WrapI64);
    i32c(func, k);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Add);
}

/// Pushes payload byte `k` of the resolved region.
fn byte_at(func: &mut Function, buf: u32, idx: u32, k: i32) {
    byte_addr(func, buf, idx, k);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

/// Sets the failure globals from the string handle in `msg_local`.
fn set_failure(func: &mut Function, status: u32, message: u32, msg: u32) {
    get(func, msg);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(func, 1);
    func.instruction(&Instruction::GlobalSet(status));
}

/// Builds `__aipo_u64_to_str(val: i64) -> i32` (unsigned decimal text).
pub(super) fn build_u64_to_str_function(alloc_func_idx: u32) -> Function {
    // param 0 = remaining (mutable); locals: 1=buf, 2=pos, 3=handle, 4=hlen, 5=k
    const BUF: u32 = 1;
    const POS: u32 = 2;
    const HANDLE: u32 = 3;
    const HLEN: u32 = 4;
    const K: u32 = 5;

    let mut func = Function::new([(2, ValType::I32), (3, ValType::I32)]);
    i32c(&mut func, 32);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, BUF);
    i32c(&mut func, 32);
    set(&mut func, POS);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, POS);
    get(&mut func, BUF);
    get(&mut func, POS);
    func.instruction(&Instruction::I32Add);
    get(&mut func, 0);
    i64c(&mut func, 10);
    func.instruction(&Instruction::I64RemU);
    func.instruction(&Instruction::I32WrapI64);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    get(&mut func, 0);
    i64c(&mut func, 10);
    func.instruction(&Instruction::I64DivU);
    set(&mut func, 0);
    get(&mut func, 0);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::BrIf(1));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    i32c(&mut func, 32);
    get(&mut func, POS);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, HLEN);
    get(&mut func, HLEN);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, HANDLE);
    get(&mut func, HANDLE);
    get(&mut func, HLEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    i32c(&mut func, 0);
    set(&mut func, K);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, K);
    get(&mut func, HLEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, HANDLE);
    get(&mut func, K);
    func.instruction(&Instruction::I32Add);
    get(&mut func, BUF);
    get(&mut func, POS);
    func.instruction(&Instruction::I32Add);
    get(&mut func, K);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    get(&mut func, K);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, K);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, HANDLE);
    func.instruction(&Instruction::End);
    func
}

/// Which family a binary read belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadKind {
    Signed,
    Unsigned,
    Float32,
    Float64,
}

/// Builds one `binary.read_*` helper: `(buf: i32, off: i64) -> i64 | f64`.
///
/// The safe-range failure (8-byte integers only) is assembled from `prefix`
/// and `suffix` pointers; pass zeroes for the other widths.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_binary_read_function(
    size: u32,
    be: bool,
    kind: ReadKind,
    status: u32,
    message: u32,
    concat_idx: u32,
    int_to_str_idx: u32,
    u64_to_str_idx: u32,
    safe_prefix: i32,
    safe_suffix: i32,
) -> Function {
    // params: 0=buf, 1=off; locals: 2=len, 3=idx, 4=result, 5=fval, 6=msg
    const LEN: u32 = 2;
    const IDX: u32 = 3;
    const RESULT: u32 = 4;
    const FVAL: u32 = 5;
    const MSG: u32 = 6;

    let mut func = Function::new([(3, ValType::I64), (1, ValType::F64), (2, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    get(&mut func, 1);
    set(&mut func, IDX);
    resolve_index(&mut func, LEN, IDX);
    bounds_trap(&mut func, LEN, IDX, i64::from(size));

    i64c(&mut func, 0);
    set(&mut func, RESULT);
    if be {
        for k in 0..size as i32 {
            get(&mut func, RESULT);
            i64c(&mut func, 8);
            func.instruction(&Instruction::I64Shl);
            set(&mut func, RESULT);
            get(&mut func, RESULT);
            byte_at(&mut func, 0, IDX, k);
            func.instruction(&Instruction::I64ExtendI32U);
            func.instruction(&Instruction::I64Or);
            set(&mut func, RESULT);
        }
    } else {
        for k in 0..size as i32 {
            get(&mut func, RESULT);
            byte_at(&mut func, 0, IDX, k);
            func.instruction(&Instruction::I64ExtendI32U);
            if k > 0 {
                i64c(&mut func, i64::from(k * 8));
                func.instruction(&Instruction::I64Shl);
            }
            func.instruction(&Instruction::I64Or);
            set(&mut func, RESULT);
        }
    }

    match kind {
        ReadKind::Signed | ReadKind::Unsigned => {
            if size < 8 && kind == ReadKind::Signed {
                let shift = 64 - i64::from(size) * 8;
                get(&mut func, RESULT);
                i64c(&mut func, shift);
                func.instruction(&Instruction::I64Shl);
                i64c(&mut func, shift);
                func.instruction(&Instruction::I64ShrS);
                set(&mut func, RESULT);
            }
            if size == 8 {
                // Safe-range failure, canon wording with the decoded value.
                get(&mut func, RESULT);
                i64c(&mut func, MAX_SAFE);
                if kind == ReadKind::Signed {
                    func.instruction(&Instruction::I64GtS);
                    get(&mut func, RESULT);
                    i64c(&mut func, -MAX_SAFE);
                    func.instruction(&Instruction::I64LtS);
                } else {
                    func.instruction(&Instruction::I64GtU);
                    i32c(&mut func, 0);
                }
                func.instruction(&Instruction::I32Or);
                func.instruction(&Instruction::If(BlockType::Empty));
                i32c(&mut func, safe_prefix);
                get(&mut func, RESULT);
                if kind == ReadKind::Unsigned {
                    func.instruction(&Instruction::Call(u64_to_str_idx));
                } else {
                    func.instruction(&Instruction::Call(int_to_str_idx));
                }
                func.instruction(&Instruction::Call(concat_idx));
                set(&mut func, MSG);
                get(&mut func, MSG);
                i32c(&mut func, safe_suffix);
                func.instruction(&Instruction::Call(concat_idx));
                set(&mut func, MSG);
                set_failure(&mut func, status, message, MSG);
                i64c(&mut func, 0);
                func.instruction(&Instruction::Return);
                func.instruction(&Instruction::End);
            }
            get(&mut func, RESULT);
        }
        ReadKind::Float32 => {
            // Exponent all-ones means NaN or infinity: canon faults.
            get(&mut func, RESULT);
            func.instruction(&Instruction::I32WrapI64);
            i32c(&mut func, 23);
            func.instruction(&Instruction::I32ShrU);
            i32c(&mut func, 0xFF);
            func.instruction(&Instruction::I32And);
            i32c(&mut func, 0xFF);
            func.instruction(&Instruction::I32Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            trap(&mut func, crate::runtime::PANIC_NON_FINITE);
            func.instruction(&Instruction::End);
            get(&mut func, RESULT);
            func.instruction(&Instruction::I32WrapI64);
            func.instruction(&Instruction::F32ReinterpretI32);
            func.instruction(&Instruction::F64PromoteF32);
            set(&mut func, FVAL);
            get(&mut func, FVAL);
        }
        ReadKind::Float64 => {
            get(&mut func, RESULT);
            i64c(&mut func, 52);
            func.instruction(&Instruction::I64ShrU);
            i64c(&mut func, 0x7FF);
            func.instruction(&Instruction::I64And);
            i64c(&mut func, 0x7FF);
            func.instruction(&Instruction::I64Eq);
            func.instruction(&Instruction::If(BlockType::Empty));
            trap(&mut func, crate::runtime::PANIC_NON_FINITE);
            func.instruction(&Instruction::End);
            get(&mut func, RESULT);
            func.instruction(&Instruction::F64ReinterpretI64);
            set(&mut func, FVAL);
            get(&mut func, FVAL);
        }
    }
    func.instruction(&Instruction::End);
    func
}

/// Builds one integer `binary.write_*` helper: `(buf, off, val) -> i64` (none).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_binary_write_int_function(
    size: u32,
    be: bool,
    lo: i64,
    hi: i64,
    status: u32,
    message: u32,
    concat_idx: u32,
    int_to_str_idx: u32,
    value_prefix: i32,
    range_suffix: i32,
) -> Function {
    // params: 0=buf, 1=off, 2=val; locals: 3=len, 4=idx, 5=msg
    const LEN: u32 = 3;
    const IDX: u32 = 4;
    const MSG: u32 = 5;

    let mut func = Function::new([(2, ValType::I64), (1, ValType::I32)]);
    // Range failure comes before the bounds fault in canon.
    get(&mut func, 2);
    i64c(&mut func, lo);
    func.instruction(&Instruction::I64LtS);
    get(&mut func, 2);
    i64c(&mut func, hi);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, value_prefix);
    get(&mut func, 2);
    func.instruction(&Instruction::Call(int_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    i32c(&mut func, range_suffix);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    set_failure(&mut func, status, message, MSG);
    i64c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    get(&mut func, 1);
    set(&mut func, IDX);
    resolve_index(&mut func, LEN, IDX);
    bounds_trap(&mut func, LEN, IDX, i64::from(size));

    for step in 0..size as i32 {
        let shift = if be {
            (size as i32 - 1 - step) * 8
        } else {
            step * 8
        };
        byte_addr(&mut func, 0, IDX, step);
        get(&mut func, 2);
        if shift > 0 {
            i64c(&mut func, i64::from(shift));
            func.instruction(&Instruction::I64ShrU);
        }
        i64c(&mut func, 0xFF);
        func.instruction(&Instruction::I64And);
        func.instruction(&Instruction::I32WrapI64);
        func.instruction(&Instruction::I32Store8(MemArg {
            offset: 4,
            align: 0,
            memory_index: 0,
        }));
    }

    i64c(&mut func, 0);
    func.instruction(&Instruction::End);
    func
}

/// Builds one float `binary.write_f*` helper: `(buf, off, val: f64) -> i64`.
pub(super) fn build_binary_write_float_function(size: u32, be: bool) -> Function {
    // params: 0=buf, 1=off, 2=val(f64); locals: 3=len, 4=idx, 5=bits
    const LEN: u32 = 3;
    const IDX: u32 = 4;
    const BITS: u32 = 5;

    let mut func = Function::new([(2, ValType::I64), (1, ValType::I64)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    get(&mut func, 1);
    set(&mut func, IDX);
    resolve_index(&mut func, LEN, IDX);
    bounds_trap(&mut func, LEN, IDX, i64::from(size));

    if size == 4 {
        get(&mut func, 2);
        func.instruction(&Instruction::F32DemoteF64);
        func.instruction(&Instruction::I32ReinterpretF32);
        func.instruction(&Instruction::I64ExtendI32U);
    } else {
        get(&mut func, 2);
        func.instruction(&Instruction::I64ReinterpretF64);
    }
    set(&mut func, BITS);

    for step in 0..size as i32 {
        let shift = if be {
            (size as i32 - 1 - step) * 8
        } else {
            step * 8
        };
        byte_addr(&mut func, 0, IDX, step);
        get(&mut func, BITS);
        if shift > 0 {
            i64c(&mut func, i64::from(shift));
            func.instruction(&Instruction::I64ShrU);
        }
        i64c(&mut func, 0xFF);
        func.instruction(&Instruction::I64And);
        func.instruction(&Instruction::I32WrapI64);
        func.instruction(&Instruction::I32Store8(MemArg {
            offset: 4,
            align: 0,
            memory_index: 0,
        }));
    }

    i64c(&mut func, 0);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_binary_write_varint(buf, off, val) -> i64` (bytes written).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_binary_write_varint_function(
    status: u32,
    message: u32,
    concat_idx: u32,
    int_to_str_idx: u32,
    value_prefix: i32,
    negative_suffix: i32,
) -> Function {
    // params: 0=buf, 1=off, 2=val; locals: 3=len, 4=idx, 5=count, 6=cur, 7=msg
    const LEN: u32 = 3;
    const IDX: u32 = 4;
    const COUNT: u32 = 5;
    const CUR: u32 = 6;
    const MSG: u32 = 7;

    let mut func = Function::new([(4, ValType::I64), (1, ValType::I32)]);
    get(&mut func, 2);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, value_prefix);
    get(&mut func, 2);
    func.instruction(&Instruction::Call(int_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    i32c(&mut func, negative_suffix);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    set_failure(&mut func, status, message, MSG);
    i64c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // count = LEB128 length of val (at least one byte).
    get(&mut func, 2);
    set(&mut func, CUR);
    i64c(&mut func, 0);
    set(&mut func, COUNT);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, COUNT);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    set(&mut func, COUNT);
    get(&mut func, CUR);
    i64c(&mut func, 7);
    func.instruction(&Instruction::I64ShrU);
    set(&mut func, CUR);
    get(&mut func, CUR);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::BrIf(1));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    get(&mut func, 1);
    set(&mut func, IDX);
    resolve_index(&mut func, LEN, IDX);
    get(&mut func, IDX);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64LtS);
    get(&mut func, IDX);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I64Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    trap(&mut func, crate::runtime::PANIC_INDEX);
    func.instruction(&Instruction::End);

    get(&mut func, 2);
    set(&mut func, CUR);
    for k in 0..10i64 {
        i64c(&mut func, k);
        get(&mut func, COUNT);
        func.instruction(&Instruction::I64LtS);
        func.instruction(&Instruction::If(BlockType::Empty));
        byte_addr(&mut func, 0, IDX, k as i32);
        get(&mut func, CUR);
        i64c(&mut func, 0x7F);
        func.instruction(&Instruction::I64And);
        get(&mut func, CUR);
        i64c(&mut func, 7);
        func.instruction(&Instruction::I64ShrU);
        i64c(&mut func, 0);
        func.instruction(&Instruction::I64Ne);
        func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
        i64c(&mut func, 0x80);
        func.instruction(&Instruction::Else);
        i64c(&mut func, 0);
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::I64Or);
        func.instruction(&Instruction::I32WrapI64);
        func.instruction(&Instruction::I32Store8(MemArg {
            offset: 4,
            align: 0,
            memory_index: 0,
        }));
        get(&mut func, CUR);
        i64c(&mut func, 7);
        func.instruction(&Instruction::I64ShrU);
        set(&mut func, CUR);
        func.instruction(&Instruction::End);
    }

    get(&mut func, COUNT);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_binary_read_varint(buf, off) -> i32` (a two-element List).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_binary_read_varint_function(
    status: u32,
    message: u32,
    concat_idx: u32,
    u64_to_str_idx: u32,
    list_new_idx: u32,
    list_set_idx: u32,
    overflow_ptr: i32,
    exceeds_prefix: i32,
    exceeds_suffix: i32,
    end_ptr: i32,
) -> Function {
    // params: 0=buf, 1=off; locals: 2=len, 3=idx, 4=result, 5=shift, 6=read,
    //         7=byte, 8=list, 9=msg
    const LEN: u32 = 2;
    const IDX: u32 = 3;
    const RESULT: u32 = 4;
    const SHIFT: u32 = 5;
    const READ: u32 = 6;
    const BYTE: u32 = 7;
    const LIST: u32 = 8;
    const MSG: u32 = 9;

    let mut func = Function::new([(6, ValType::I64), (3, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    get(&mut func, 1);
    set(&mut func, IDX);
    resolve_index(&mut func, LEN, IDX);
    get(&mut func, IDX);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64LtS);
    get(&mut func, IDX);
    get(&mut func, LEN);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    trap(&mut func, crate::runtime::PANIC_INDEX);
    func.instruction(&Instruction::End);

    i64c(&mut func, 0);
    set(&mut func, RESULT);
    i64c(&mut func, 0);
    set(&mut func, SHIFT);
    i64c(&mut func, 0);
    set(&mut func, READ);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, IDX);
    get(&mut func, READ);
    func.instruction(&Instruction::I64Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I64GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, 0);
    get(&mut func, IDX);
    get(&mut func, READ);
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, BYTE);
    get(&mut func, READ);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    set(&mut func, READ);

    // Overflow: shift past 64 bits, or payload bits that do not fit at 63.
    get(&mut func, SHIFT);
    i64c(&mut func, 64);
    func.instruction(&Instruction::I64GeU);
    get(&mut func, SHIFT);
    i64c(&mut func, 63);
    func.instruction(&Instruction::I64Eq);
    get(&mut func, BYTE);
    i64c(&mut func, 0x7F);
    func.instruction(&Instruction::I64And);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64GtU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, overflow_ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, RESULT);
    get(&mut func, BYTE);
    i64c(&mut func, 0x7F);
    func.instruction(&Instruction::I64And);
    get(&mut func, SHIFT);
    func.instruction(&Instruction::I64Shl);
    func.instruction(&Instruction::I64Or);
    set(&mut func, RESULT);

    get(&mut func, BYTE);
    i64c(&mut func, 0x80);
    func.instruction(&Instruction::I64And);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, RESULT);
    i64c(&mut func, MAX_SAFE);
    func.instruction(&Instruction::I64GtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, exceeds_prefix);
    get(&mut func, RESULT);
    func.instruction(&Instruction::Call(u64_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    i32c(&mut func, exceeds_suffix);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    set_failure(&mut func, status, message, MSG);
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    i32c(&mut func, 2);
    func.instruction(&Instruction::Call(list_new_idx));
    set(&mut func, LIST);
    get(&mut func, LIST);
    i32c(&mut func, 0);
    get(&mut func, RESULT);
    func.instruction(&Instruction::Call(list_set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, LIST);
    i32c(&mut func, 1);
    get(&mut func, READ);
    func.instruction(&Instruction::Call(list_set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, LIST);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, SHIFT);
    i64c(&mut func, 7);
    func.instruction(&Instruction::I64Add);
    set(&mut func, SHIFT);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    i32c(&mut func, end_ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(&mut func, 0);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_binary_slice(buf, start, end) -> i32` with canon clamping:
/// a negative bound counts from the end, then both clamp into `[0, len]`.
pub(super) fn build_binary_slice_function(slice_idx: u32) -> Function {
    // params: 0=buf, 1=start, 2=end; locals: 3=len, 4=s, 5=e
    const LEN: u32 = 3;
    const S: u32 = 4;
    const E: u32 = 5;

    let mut func = Function::new([(3, ValType::I64)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, LEN);
    for (param, local) in [(1u32, S), (2u32, E)] {
        // Negative counts from the end (floored at 0); positive clamps to len.
        get(&mut func, param);
        i64c(&mut func, 0);
        func.instruction(&Instruction::I64LtS);
        func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
        get(&mut func, LEN);
        get(&mut func, param);
        func.instruction(&Instruction::I64Add);
        set(&mut func, local);
        get(&mut func, local);
        i64c(&mut func, 0);
        func.instruction(&Instruction::I64LtS);
        func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
        i64c(&mut func, 0);
        func.instruction(&Instruction::Else);
        get(&mut func, local);
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::Else);
        get(&mut func, param);
        get(&mut func, LEN);
        func.instruction(&Instruction::I64GtS);
        func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
        get(&mut func, LEN);
        func.instruction(&Instruction::Else);
        get(&mut func, param);
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::End);
        set(&mut func, local);
    }
    get(&mut func, 0);
    get(&mut func, S);
    func.instruction(&Instruction::I32WrapI64);
    get(&mut func, E);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::End);
    func
}
