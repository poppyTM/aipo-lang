//! Pure `path` helpers: absolute check, normalization, basename/dirname/ext,
//! and join. Canon treats both `/` and `\` as separators and resolves `.`/`..`
//! segments without touching the filesystem, so these helpers work byte-wise
//! on the shared `[len: i32][payload]` string layout.

use wasm_encoder::{BlockType, Function, Instruction, MemArg, ValType};

fn get(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalGet(local));
}

fn set(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalSet(local));
}

fn tee(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalTee(local));
}

fn i32c(func: &mut Function, value: i32) {
    func.instruction(&Instruction::I32Const(value));
}

fn len_of(func: &mut Function, ptr: u32) {
    get(func, ptr);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
}

/// Pushes the address of `ptr[index]`; the value follows, then [`commit_byte`].
fn addr_of(func: &mut Function, ptr: u32, index: u32) {
    get(func, ptr);
    get(func, index);
    func.instruction(&Instruction::I32Add);
}

fn commit_byte(func: &mut Function) {
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

/// Pushes `ptr[index]`, where `index` is already on the stack.
fn byte_at_stack(func: &mut Function, ptr: u32) {
    get(func, ptr);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

/// Pushes `ptr[index]` for a byte held in local `index`.
fn byte_at(func: &mut Function, ptr: u32, index: u32) {
    get(func, index);
    byte_at_stack(func, ptr);
}

/// Pushes 1 when local `byte` is `/` or `\`, else 0.
fn push_is_sep(func: &mut Function, byte: u32) {
    get(func, byte);
    i32c(func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    get(func, byte);
    i32c(func, i32::from(b'\\'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
}

/// Pushes 1 when local `byte` is an ASCII letter, else 0.
fn push_is_alpha(func: &mut Function, byte: u32) {
    get(func, byte);
    i32c(func, i32::from(b'A'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'Z'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    get(func, byte);
    i32c(func, i32::from(b'a'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'z'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::I32Or);
}

/// Builds `__aipo_path_is_absolute(ptr: i32) -> i32`, answering 1 or 0.
pub(super) fn build_path_is_absolute_function() -> Function {
    // param 0 = ptr; locals: 1=len, 2=b
    const LEN: u32 = 1;
    const B: u32 = 2;

    let mut func = Function::new([(2, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);

    get(&mut func, LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, LEN);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    i32c(&mut func, 1);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, i32::from(b':'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_alpha(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    i32c(&mut func, 2);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    func.instruction(&Instruction::End);
    func
}

/// Emits a Block/Loop scan that skips separator bytes starting at local `i`.
fn skip_separators(func: &mut Function, i: u32, len: u32, scratch: u32) {
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    get(func, len);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, 0, i);
    set(func, scratch);
    push_is_sep(func, scratch);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::BrIf(1));
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Emits a Block/Loop scan that advances local `i` to the next separator.
fn scan_segment(func: &mut Function, i: u32, len: u32, scratch: u32) {
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    get(func, len);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, 0, i);
    set(func, scratch);
    push_is_sep(func, scratch);
    func.instruction(&Instruction::BrIf(1));
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_path_normalize(ptr: i32) -> i32`.
///
/// Mirrors canon's segment stack: empty and `.` segments drop, `..` pops the
/// top segment (or is kept at the front of a relative path), and a Windows
/// drive prefix is preserved.
pub(super) fn build_path_normalize_function(alloc_func_idx: u32, dot_ptr: i32) -> Function {
    // param 0 = src; locals: 1=len, 2=is_abs, 3=drive, 4=trailing, 5=i,
    // 6=out, 7=out_len, 8=stack, 9=count, 10=seg_start, 11=seg_len,
    // 12=top_start, 13=top_len, 14=k, 15=j, 16=b, 17=tmp
    const LEN: u32 = 1;
    const IS_ABS: u32 = 2;
    const DRIVE: u32 = 3;
    const TRAILING: u32 = 4;
    const I: u32 = 5;
    const OUT: u32 = 6;
    const OUT_LEN: u32 = 7;
    const STACK: u32 = 8;
    const COUNT: u32 = 9;
    const SEG_START: u32 = 10;
    const SEG_LEN: u32 = 11;
    const TOP_START: u32 = 12;
    const TOP_LEN: u32 = 13;
    const K: u32 = 14;
    const J: u32 = 15;
    const B: u32 = 16;
    const TMP: u32 = 17;
    const DOTDOT: u32 = 18;

    let mut func = Function::new([(18, ValType::I32)]);

    len_of(&mut func, 0);
    set(&mut func, LEN);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, dot_ptr);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // is_abs = first byte is a separator.
    i32c(&mut func, 0);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    set(&mut func, IS_ABS);

    // trailing = last byte is a separator.
    get(&mut func, LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    set(&mut func, TRAILING);

    // drive = 2 for a `C:` prefix.
    i32c(&mut func, 0);
    set(&mut func, DRIVE);
    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    push_is_alpha(&mut func, B);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, i32::from(b':'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 2);
    set(&mut func, DRIVE);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Segment stack: (start, len) pairs, at most one entry per input byte.
    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, STACK);
    i32c(&mut func, 0);
    set(&mut func, COUNT);
    get(&mut func, DRIVE);
    set(&mut func, I);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    skip_separators(&mut func, I, LEN, B);
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    set(&mut func, SEG_START);
    scan_segment(&mut func, I, LEN, B);
    get(&mut func, I);
    get(&mut func, SEG_START);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, SEG_LEN);

    // Segment handling with flat conditions (no nested Ifs): local B is
    // "handled" once the segment is dropped, popped for, or pushed.
    i32c(&mut func, 0);
    set(&mut func, B);
    // "." drops.
    get(&mut func, SEG_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Eq);
    byte_at(&mut func, 0, SEG_START);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, B);
    func.instruction(&Instruction::End);

    // is_dotdot in TMP: seg_len == 2 and both bytes are '.'. The byte reads
    // are safe when seg_len is 1: the And-chain short-circuits nothing, but
    // the second byte is at most the separator or slack past the payload.
    get(&mut func, SEG_LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Eq);
    byte_at(&mut func, 0, SEG_START);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32And);
    get(&mut func, SEG_START);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32And);
    set(&mut func, DOTDOT);

    // ".." with a poppable top pops it; the top is poppable when it is not
    // itself "..". Computed flat into local J (1 = poppable).
    i32c(&mut func, 0);
    set(&mut func, J);
    get(&mut func, DOTDOT);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, STACK);
    get(&mut func, COUNT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TOP_START);
    get(&mut func, STACK);
    get(&mut func, COUNT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TOP_LEN);
    // poppable = top_len != 2 || top0 != '.' || top1 != '.'
    get(&mut func, TOP_LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Ne);
    byte_at(&mut func, 0, TOP_START);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::I32Or);
    get(&mut func, TOP_START);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::I32Or);
    set(&mut func, J);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Apply "..": pop when poppable, keep when relative with nothing to pop.
    // Either way the segment is handled and never reaches the plain push.
    get(&mut func, J);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COUNT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, COUNT);
    i32c(&mut func, 1);
    set(&mut func, B);
    func.instruction(&Instruction::End);
    get(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    get(&mut func, DOTDOT);
    func.instruction(&Instruction::I32And);
    get(&mut func, IS_ABS);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    push_segment(&mut func, STACK, COUNT, SEG_START, SEG_LEN);
    i32c(&mut func, 1);
    set(&mut func, B);
    func.instruction(&Instruction::End);
    // A ".." that was neither popped nor kept (absolute root) is dropped.
    get(&mut func, DOTDOT);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, B);
    func.instruction(&Instruction::End);

    get(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    push_segment(&mut func, STACK, COUNT, SEG_START, SEG_LEN);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Output buffer: worst case keeps every input byte plus one separator
    // per segment, so twice the input length plus slack always fits.
    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Mul);
    i32c(&mut func, 16);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, OUT);
    i32c(&mut func, 0);
    set(&mut func, OUT_LEN);

    get(&mut func, DRIVE);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, IS_ABS);
    func.instruction(&Instruction::If(BlockType::Empty));
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, i32::from(b'/'));
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Else);
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, 0);
    byte_at_stack(&mut func, 0);
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, 1);
    byte_at_stack(&mut func, 0);
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, i32::from(b'/'));
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    func.instruction(&Instruction::End);

    get(&mut func, COUNT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, dot_ptr);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, OUT);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    set(&mut func, K);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, K);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, K);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, i32::from(b'/'));
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    func.instruction(&Instruction::End);
    get(&mut func, STACK);
    get(&mut func, K);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TOP_START);
    get(&mut func, STACK);
    get(&mut func, K);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TOP_LEN);
    i32c(&mut func, 0);
    set(&mut func, J);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, J);
    get(&mut func, TOP_LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    addr_of(&mut func, OUT, OUT_LEN);
    get(&mut func, TOP_START);
    get(&mut func, J);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    commit_byte(&mut func);
    get(&mut func, J);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, J);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, K);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, K);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, TRAILING);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::Else);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, OUT);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    addr_of(&mut func, OUT, OUT_LEN);
    i32c(&mut func, i32::from(b'/'));
    commit_byte(&mut func);
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, OUT);
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, OUT);
    func.instruction(&Instruction::End);
    func
}

/// Pushes `(seg_start, seg_len)` onto the segment stack at `count`.
fn push_segment(func: &mut Function, stack: u32, count: u32, seg_start: u32, seg_len: u32) {
    get(func, stack);
    get(func, count);
    i32c(func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    get(func, seg_start);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(func, stack);
    get(func, count);
    i32c(func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    get(func, seg_len);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    get(func, count);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, count);
}

/// Trims trailing separators: local `end` becomes the clean end of `ptr`.
fn clean_end(func: &mut Function, len: u32, end: u32, scratch: u32) {
    get(func, len);
    set(func, end);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, end);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::BrIf(1));
    get(func, end);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(func, scratch);
    byte_at_stack(func, 0);
    set(func, scratch);
    push_is_sep(func, scratch);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::BrIf(1));
    get(func, end);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    set(func, end);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Finds the last separator before local `end` of param 0; answers it in `found`
/// (-1 when there is none) and the base start in `base_start`.
fn base_start_of(func: &mut Function, end: u32, found: u32, base_start: u32, scratch: u32) {
    get(func, end);
    set(func, base_start);
    i32c(func, -1);
    set(func, found);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, base_start);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::BrIf(1));
    get(func, base_start);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(func, scratch);
    byte_at_stack(func, 0);
    set(func, scratch);
    push_is_sep(func, scratch);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, base_start);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    set(func, found);
    get(func, base_start);
    // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
    func.instruction(&Instruction::BrIf(2));
    func.instruction(&Instruction::End);
    get(func, base_start);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    set(func, base_start);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_path_basename(ptr: i32, ext: i32) -> i32`.
pub(super) fn build_path_basename_function(slice_idx: u32) -> Function {
    // params: 0=ptr, 1=ext; locals: 2=len, 3=end, 4=base_start, 5=found,
    //         6=ext_len, 7=k, 8=match, 9=b
    const LEN: u32 = 2;
    const END: u32 = 3;
    const BASE_START: u32 = 4;
    const FOUND: u32 = 5;
    const EXT_LEN: u32 = 6;
    const K: u32 = 7;
    const MATCH: u32 = 8;
    const B: u32 = 9;

    let mut func = Function::new([(8, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);
    clean_end(&mut func, LEN, END, B);
    base_start_of(&mut func, END, FOUND, BASE_START, B);
    len_of(&mut func, 1);
    set(&mut func, EXT_LEN);

    // Strip the suffix when it matches and the base is longer than it. MATCH
    // starts at 1 and clears on the first differing byte.
    i32c(&mut func, 1);
    set(&mut func, MATCH);
    get(&mut func, EXT_LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    set(&mut func, MATCH);
    func.instruction(&Instruction::End);
    get(&mut func, END);
    get(&mut func, BASE_START);
    func.instruction(&Instruction::I32Sub);
    get(&mut func, EXT_LEN);
    func.instruction(&Instruction::I32LeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    set(&mut func, MATCH);
    func.instruction(&Instruction::End);
    i32c(&mut func, 0);
    set(&mut func, K);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, K);
    get(&mut func, EXT_LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, END);
    get(&mut func, EXT_LEN);
    func.instruction(&Instruction::I32Sub);
    get(&mut func, K);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, B);
    byte_at_stack(&mut func, 0);
    set(&mut func, B);
    get(&mut func, K);
    byte_at_stack(&mut func, 1);
    get(&mut func, B);
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    set(&mut func, MATCH);
    func.instruction(&Instruction::End);
    get(&mut func, K);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, K);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, MATCH);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, END);
    get(&mut func, EXT_LEN);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, END);
    func.instruction(&Instruction::End);

    get(&mut func, 0);
    get(&mut func, BASE_START);
    get(&mut func, END);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_path_dirname(ptr: i32) -> i32`.
pub(super) fn build_path_dirname_function(
    slice_idx: u32,
    is_abs_idx: u32,
    slash_ptr: i32,
    dot_ptr: i32,
) -> Function {
    // param 0 = ptr; locals: 1=len, 2=end, 3=base_start, 4=found, 5=b
    const LEN: u32 = 1;
    const END: u32 = 2;
    const BASE_START: u32 = 3;
    const FOUND: u32 = 4;
    const B: u32 = 5;

    let mut func = Function::new([(5, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);
    clean_end(&mut func, LEN, END, B);
    base_start_of(&mut func, END, FOUND, BASE_START, B);

    get(&mut func, FOUND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    func.instruction(&Instruction::Call(is_abs_idx));
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    i32c(&mut func, slash_ptr);
    func.instruction(&Instruction::Else);
    i32c(&mut func, dot_ptr);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, FOUND);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, slash_ptr);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, 0);
    i32c(&mut func, 0);
    get(&mut func, FOUND);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_path_ext(ptr: i32) -> i32`.
pub(super) fn build_path_ext_function(slice_idx: u32) -> Function {
    // param 0 = ptr; locals: 1=len, 2=end, 3=base_start, 4=found, 5=b, 6=j
    const LEN: u32 = 1;
    const END: u32 = 2;
    const BASE_START: u32 = 3;
    const FOUND: u32 = 4;
    const B: u32 = 5;
    const J: u32 = 6;

    let mut func = Function::new([(6, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);
    clean_end(&mut func, LEN, END, B);
    base_start_of(&mut func, END, FOUND, BASE_START, B);
    get(&mut func, END);
    set(&mut func, J);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, J);
    get(&mut func, BASE_START);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32LeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, J);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, J);
    byte_at(&mut func, 0, J);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    get(&mut func, J);
    get(&mut func, END);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, 0);
    i32c(&mut func, 0);
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_path_join(list: i32) -> i32` over a `List` of String handles.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_path_join_function(
    list_len_idx: u32,
    list_get_idx: u32,
    concat_idx: u32,
    is_abs_idx: u32,
    normalize_idx: u32,
    slash_ptr: i32,
    dot_ptr: i32,
    empty_ptr: i32,
) -> Function {
    // param 0 = list; locals: 1=count, 2=idx, 3=part, 4=cur, 5=b, 6=tmp, 7=clen
    const COUNT: u32 = 1;
    const IDX: u32 = 2;
    const PART: u32 = 3;
    const CUR: u32 = 4;
    const B: u32 = 5;
    const TMP: u32 = 6;
    const CLEN: u32 = 7;

    let mut func = Function::new([(7, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, COUNT);
    i32c(&mut func, empty_ptr);
    set(&mut func, CUR);
    i32c(&mut func, 0);
    set(&mut func, IDX);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, IDX);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, 0);
    get(&mut func, IDX);
    func.instruction(&Instruction::Call(list_get_idx));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, PART);

    // Replace when the part is absolute or the accumulator is empty/".".
    // All three tests are computed flat (no nested If): the accumulator byte
    // is read even when empty, which is harmless because the length test in
    // the same And-chain rejects that case.
    get(&mut func, PART);
    func.instruction(&Instruction::Call(is_abs_idx));
    len_of(&mut func, CUR);
    tee(&mut func, CLEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Or);
    get(&mut func, CLEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Eq);
    i32c(&mut func, 0);
    byte_at_stack(&mut func, CUR);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PART);
    set(&mut func, CUR);
    func.instruction(&Instruction::Else);
    // Append "/" unless the accumulator already ends in a separator.
    get(&mut func, CLEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, CUR);
    set(&mut func, B);
    push_is_sep(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, CUR);
    i32c(&mut func, slash_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, CUR);
    func.instruction(&Instruction::End);
    get(&mut func, CUR);
    get(&mut func, PART);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, CUR);
    func.instruction(&Instruction::End);

    get(&mut func, IDX);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, IDX);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, COUNT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, dot_ptr);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, CUR);
    func.instruction(&Instruction::Call(normalize_idx));
    func.instruction(&Instruction::End);
    func
}
