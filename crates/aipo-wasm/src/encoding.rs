//! Encoding helpers shared by the `encoding` module and the `String.encode` /
//! `Bytes.decode` methods.
//!
//! Canon makes invalid input a recoverable failure, never a trap, so a decoder
//! records the VM's message in the failure globals and answers a zero handle.
//! Strings and `Bytes` share the `[len: i32][payload]` layout, which lets the
//! same helper serve both sides; a decoder still copies its output, because
//! `Bytes` is mutable and by value.

use wasm_encoder::{BlockType, Function, Instruction, MemArg, ValType};

/// Offsets inside the table block embedded by [`crate::encoding::tables`].
const STD_TABLE: i32 = 0;
const DECODE_TABLE: i32 = 128;
/// Byte that marks a character the base64 decoder rejects.
const DECODE_INVALID: u8 = 0xFF;

/// Builds the 384-byte table block: two 64-byte encode alphabets followed by a
/// 256-byte decode table (`0xFF` marks a byte that is not base64).
pub(super) fn tables() -> Vec<u8> {
    let mut out = Vec::with_capacity(384);
    out.extend_from_slice(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/");
    out.extend_from_slice(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_");
    for byte in 0..=255u8 {
        out.push(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => DECODE_INVALID,
        });
    }
    out
}

fn get(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalGet(local));
}

fn set(func: &mut Function, local: u32) {
    func.instruction(&Instruction::LocalSet(local));
}

fn i32c(func: &mut Function, value: i32) {
    func.instruction(&Instruction::I32Const(value));
}

fn u8_load(func: &mut Function, ptr: u32, index: u32) {
    get(func, ptr);
    get(func, index);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

/// Pushes the address of `ptr[index]`; the value follows, then [`commit_u8`].
fn u8_addr(func: &mut Function, ptr: u32, index: u32) {
    get(func, ptr);
    get(func, index);
    func.instruction(&Instruction::I32Add);
}

fn commit_u8(func: &mut Function) {
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

/// Records `message_ptr` in the failure globals and returns a zero handle.
fn fail(func: &mut Function, status: u32, message: u32, message_ptr: i32) {
    i32c(func, message_ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(func, 0);
    func.instruction(&Instruction::Return);
}

/// Pushes `valid_up_to << 32 | error_len` and returns it from the validator.
fn utf8_error(func: &mut Function, valid: u32, len: Len) {
    get(func, valid);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::I64Const(32));
    func.instruction(&Instruction::I64Shl);
    match len {
        Len::Const(value) => {
            func.instruction(&Instruction::I64Const(i64::from(value)));
        }
        Len::Local(local) => {
            get(func, local);
            func.instruction(&Instruction::I64ExtendI32U);
        }
    }
    func.instruction(&Instruction::I64Or);
    func.instruction(&Instruction::Return);
}

enum Len {
    Const(i32),
    Local(u32),
}

/// Builds `__aipo_utf8_check(ptr: i32) -> i64`.
///
/// Answers `-1` when the payload is valid UTF-8. Otherwise the high half of the
/// result is `valid_up_to` and the low half is `error_len`, with `0` meaning the
/// input ended in the middle of a sequence — the two facts the VM's
/// `std::str::Utf8Error` exposes.
pub(super) fn build_utf8_check_function() -> Function {
    // param 0 = ptr; locals: 1=len, 2=i, 3=b0, 4=need, 5=lo, 6=hi, 7=k, 8=b
    const LEN: u32 = 1;
    const I: u32 = 2;
    const B0: u32 = 3;
    const NEED: u32 = 4;
    const LO: u32 = 5;
    const HI: u32 = 6;
    const K: u32 = 7;
    const B: u32 = 8;

    let mut func = Function::new([(8, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);
    i32c(&mut func, 0);
    set(&mut func, I);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));

    u8_load(&mut func, 0, I);
    set(&mut func, B0);

    // ASCII advances one byte.
    get(&mut func, B0);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(1));
    func.instruction(&Instruction::End);

    // 0x80..=0xC1 is a stray continuation or an overlong lead: one invalid byte.
    get(&mut func, B0);
    i32c(&mut func, 0xC2);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Const(1));
    func.instruction(&Instruction::End);

    // The lead byte decides how many continuation bytes follow and, for the
    // edge values E0/ED/F0/F4, narrows the range the first one may take.
    i32c(&mut func, 0);
    set(&mut func, NEED);
    i32c(&mut func, 0x80);
    set(&mut func, LO);
    i32c(&mut func, 0xBF);
    set(&mut func, HI);

    get(&mut func, B0);
    i32c(&mut func, 0xE0);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 2);
    set(&mut func, NEED);
    func.instruction(&Instruction::End);

    get(&mut func, B0);
    i32c(&mut func, 0xE0);
    func.instruction(&Instruction::I32GeU);
    get(&mut func, B0);
    i32c(&mut func, 0xF0);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 3);
    set(&mut func, NEED);
    // `E0` excludes the overlong second byte, `ED` the surrogate range.
    get(&mut func, B0);
    i32c(&mut func, 0xE0);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0xA0);
    set(&mut func, LO);
    func.instruction(&Instruction::End);
    get(&mut func, B0);
    i32c(&mut func, 0xED);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0x9F);
    set(&mut func, HI);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, B0);
    i32c(&mut func, 0xF0);
    func.instruction(&Instruction::I32GeU);
    get(&mut func, B0);
    i32c(&mut func, 0xF5);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 4);
    set(&mut func, NEED);
    // `F0` excludes overlong, `F4` excludes code points past U+10FFFF.
    get(&mut func, B0);
    i32c(&mut func, 0xF0);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0x90);
    set(&mut func, LO);
    func.instruction(&Instruction::End);
    get(&mut func, B0);
    i32c(&mut func, 0xF4);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0x8F);
    set(&mut func, HI);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // 0xF5..=0xFF can never start a sequence.
    get(&mut func, NEED);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Const(1));
    func.instruction(&Instruction::End);

    // A truncated sequence is reported without a length.
    get(&mut func, I);
    get(&mut func, NEED);
    func.instruction(&Instruction::I32Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Const(0));
    func.instruction(&Instruction::End);

    // The byte right after the lead has its own range.
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, K);
    u8_load(&mut func, 0, K);
    set(&mut func, B);
    get(&mut func, B);
    get(&mut func, LO);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Const(1));
    func.instruction(&Instruction::End);
    get(&mut func, B);
    get(&mut func, HI);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Const(1));
    func.instruction(&Instruction::End);

    i32c(&mut func, 2);
    set(&mut func, K);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, K);
    get(&mut func, NEED);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, 0);
    get(&mut func, I);
    func.instruction(&Instruction::I32Add);
    get(&mut func, K);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Local(K));
    func.instruction(&Instruction::End);
    get(&mut func, B);
    i32c(&mut func, 0xBF);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    utf8_error(&mut func, I, Len::Local(K));
    func.instruction(&Instruction::End);
    get(&mut func, K);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, K);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, I);
    get(&mut func, NEED);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    func.instruction(&Instruction::I64Const(-1));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_bytes_decode(ptr: i32) -> i32`: `Bytes.decode()`.
///
/// Copies the payload (a `Bytes` is mutable, so the string must not alias it)
/// and raises `invalid utf-8: <Utf8Error>` when the bytes are not valid UTF-8.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_bytes_decode_function(
    check_idx: u32,
    slice_idx: u32,
    concat_idx: u32,
    int_to_str_idx: u32,
    status: u32,
    message: u32,
    prefix: i32,
    sequence: i32,
    from_index: i32,
    incomplete: i32,
) -> Function {
    // param 0 = ptr; locals: 1=code(i64), 2=error_len, 3=valid_up_to, 4=msg
    const CODE: u32 = 1;
    const ERR: u32 = 2;
    const VALID: u32 = 3;
    const MSG: u32 = 4;

    let mut func = Function::new([(1, ValType::I64), (3, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::Call(check_idx));
    set(&mut func, CODE);

    get(&mut func, CODE);
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    i32c(&mut func, 0);
    i32c(&mut func, i32::MAX);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, CODE);
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, ERR);
    get(&mut func, CODE);
    func.instruction(&Instruction::I64Const(32));
    func.instruction(&Instruction::I64ShrU);
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, VALID);

    get(&mut func, ERR);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, incomplete);
    get(&mut func, VALID);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(int_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    func.instruction(&Instruction::Else);
    i32c(&mut func, sequence);
    get(&mut func, ERR);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(int_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    i32c(&mut func, from_index);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    get(&mut func, VALID);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(int_to_str_idx));
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    func.instruction(&Instruction::End);

    i32c(&mut func, prefix);
    get(&mut func, MSG);
    func.instruction(&Instruction::Call(concat_idx));
    func.instruction(&Instruction::GlobalSet(message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(&mut func, 0);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_utf8_decode(ptr: i32) -> i32`: `encoding.utf8_decode`.
///
/// Validates, copies, then normalizes to NFC. Canon words the failure
/// differently here than in `Bytes.decode`, so the message is a fixed string.
pub(super) fn build_utf8_decode_function(
    check_idx: u32,
    slice_idx: u32,
    nfc_idx: u32,
    status: u32,
    message: u32,
    message_ptr: i32,
) -> Function {
    let mut func = Function::new([]);

    get(&mut func, 0);
    func.instruction(&Instruction::Call(check_idx));
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    i32c(&mut func, 0);
    i32c(&mut func, i32::MAX);
    func.instruction(&Instruction::Call(slice_idx));
    func.instruction(&Instruction::Call(nfc_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    fail(&mut func, status, message, message_ptr);
    i32c(&mut func, 0);
    func.instruction(&Instruction::End);
    func
}

/// Pushes the alphabet character for a 6-bit `index`.
fn table_char(func: &mut Function, tables: i32, url: u32, index: u32) {
    get(func, url);
    i32c(func, 64);
    func.instruction(&Instruction::I32Mul);
    get(func, index);
    func.instruction(&Instruction::I32Add);
    i32c(func, tables + STD_TABLE);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 0,
        align: 0,
        memory_index: 0,
    }));
}

/// Writes one alphabet character at `dst[out]` and advances `out`.
fn put_table_char(func: &mut Function, dst: u32, out: u32, tables: i32, url: u32, index: u32) {
    u8_addr(func, dst, out);
    table_char(func, tables, url, index);
    commit_u8(func);
    get(func, out);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, out);
}

/// Builds `__aipo_base64_encode(src: i32, url: i32) -> i32`.
///
/// Standard base64 pads to a multiple of four; the URL-safe alphabet does not.
pub(super) fn build_base64_encode_function(alloc_func_idx: u32, tables: i32) -> Function {
    // params: 0=src, 1=url; locals: 2=len, 3=i, 4=dst, 5=b0, 6=b1, 7=b2,
    //         8=out, 9=index
    const LEN: u32 = 2;
    const I: u32 = 3;
    const DST: u32 = 4;
    const B0: u32 = 5;
    const B1: u32 = 6;
    const B2: u32 = 7;
    const OUT: u32 = 8;
    const INDEX: u32 = 9;

    let mut func = Function::new([(8, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);

    // out_len = ceil(len / 3) * 4, stored as the handle's length header.
    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32DivU);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Mul);
    set(&mut func, OUT);
    get(&mut func, OUT);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, DST);
    get(&mut func, DST);
    get(&mut func, OUT);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));

    i32c(&mut func, 0);
    set(&mut func, I);
    i32c(&mut func, 0);
    set(&mut func, OUT);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));

    u8_load(&mut func, 0, I);
    set(&mut func, B0);
    i32c(&mut func, 0);
    set(&mut func, B1);
    i32c(&mut func, 0);
    set(&mut func, B2);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    get(&mut func, I);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 5,
        align: 0,
        memory_index: 0,
    }));
    set(&mut func, B1);
    func.instruction(&Instruction::End);
    get(&mut func, I);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 0);
    get(&mut func, I);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 6,
        align: 0,
        memory_index: 0,
    }));
    set(&mut func, B2);
    func.instruction(&Instruction::End);

    get(&mut func, B0);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32ShrU);
    set(&mut func, INDEX);
    put_table_char(&mut func, DST, OUT, tables, 1, INDEX);

    get(&mut func, B0);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Shl);
    get(&mut func, B1);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32ShrU);
    func.instruction(&Instruction::I32Or);
    set(&mut func, INDEX);
    put_table_char(&mut func, DST, OUT, tables, 1, INDEX);

    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, B1);
    i32c(&mut func, 0xF);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Shl);
    get(&mut func, B2);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32ShrU);
    func.instruction(&Instruction::I32Or);
    set(&mut func, INDEX);
    put_table_char(&mut func, DST, OUT, tables, 1, INDEX);
    func.instruction(&Instruction::Else);
    get(&mut func, 1);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    u8_addr(&mut func, DST, OUT);
    i32c(&mut func, i32::from(b'='));
    commit_u8(&mut func);
    get(&mut func, OUT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, I);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, B2);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    set(&mut func, INDEX);
    put_table_char(&mut func, DST, OUT, tables, 1, INDEX);
    func.instruction(&Instruction::Else);
    get(&mut func, 1);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    u8_addr(&mut func, DST, OUT);
    i32c(&mut func, i32::from(b'='));
    commit_u8(&mut func);
    get(&mut func, OUT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, I);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // The header was seeded with the padded length; URL-safe output is shorter,
    // so the count actually written becomes the length.
    get(&mut func, DST);
    get(&mut func, OUT);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));

    get(&mut func, DST);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_base64_decode(src: i32) -> i32`.
///
/// The alphabet accepts both the standard and URL-safe characters, as canon
/// does, and the input is trimmed first.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_base64_decode_function(
    trim_idx: u32,
    bytes_new_idx: u32,
    tables: i32,
    status: u32,
    message: u32,
    padding_msg: i32,
    character_msg: i32,
    bits_msg: i32,
) -> Function {
    // param 0 = src; locals: 1=trimmed, 2=len, 3=i, 4=buf, 5=bits, 6=dst,
    //         7=out, 8=value, 9=scratch (trailing padding, then out_len)
    const TRIMMED: u32 = 1;
    const LEN: u32 = 2;
    const I: u32 = 3;
    const BUF: u32 = 4;
    const BITS: u32 = 5;
    const DST: u32 = 6;
    const OUT: u32 = 7;
    const VALUE: u32 = 8;
    const SCRATCH: u32 = 9;

    let mut func = Function::new([(9, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::Call(trim_idx));
    set(&mut func, TRIMMED);
    get(&mut func, TRIMMED);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);

    get(&mut func, LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(bytes_new_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // Count trailing '=' before looking at the payload characters.
    i32c(&mut func, 0);
    set(&mut func, SCRATCH);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, SCRATCH);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, TRIMMED);
    get(&mut func, LEN);
    get(&mut func, SCRATCH);
    func.instruction(&Instruction::I32Sub);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    i32c(&mut func, i32::from(b'='));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, SCRATCH);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, SCRATCH);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, SCRATCH);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, padding_msg);
    func.instruction(&Instruction::End);
    get(&mut func, LEN);
    get(&mut func, SCRATCH);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, LEN);

    // Every remaining character contributes six bits; whole bytes are kept.
    get(&mut func, LEN);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32Mul);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32DivU);
    set(&mut func, SCRATCH);
    get(&mut func, SCRATCH);
    func.instruction(&Instruction::Call(bytes_new_idx));
    set(&mut func, DST);

    i32c(&mut func, 0);
    set(&mut func, BUF);
    i32c(&mut func, 0);
    set(&mut func, BITS);
    i32c(&mut func, 0);
    set(&mut func, OUT);
    i32c(&mut func, 0);
    set(&mut func, I);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::BrIf(1));

    u8_load(&mut func, TRIMMED, I);
    i32c(&mut func, tables + DECODE_TABLE);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 0,
        align: 0,
        memory_index: 0,
    }));
    set(&mut func, VALUE);
    get(&mut func, VALUE);
    i32c(&mut func, i32::from(DECODE_INVALID));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, character_msg);
    func.instruction(&Instruction::End);

    get(&mut func, BUF);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32Shl);
    get(&mut func, VALUE);
    func.instruction(&Instruction::I32Or);
    set(&mut func, BUF);
    get(&mut func, BITS);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32Add);
    set(&mut func, BITS);

    get(&mut func, BITS);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, BITS);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, BITS);
    u8_addr(&mut func, DST, OUT);
    get(&mut func, BUF);
    get(&mut func, BITS);
    func.instruction(&Instruction::I32ShrU);
    commit_u8(&mut func);
    get(&mut func, OUT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT);
    func.instruction(&Instruction::End);

    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Six leftover bits cannot come from a whole character, and a partial byte
    // must carry zero padding.
    get(&mut func, BITS);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, bits_msg);
    func.instruction(&Instruction::End);
    get(&mut func, BITS);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::Else);
    get(&mut func, BUF);
    i32c(&mut func, 1);
    get(&mut func, BITS);
    func.instruction(&Instruction::I32Shl);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::Else);
    fail(&mut func, status, message, bits_msg);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, DST);
    func.instruction(&Instruction::End);
    func
}

/// Places the lowercase value of a hexadecimal digit in `dst`; `-1` when the
/// byte is not one.
fn hex_digit(func: &mut Function, byte: u32, dst: u32) {
    get(func, byte);
    i32c(func, i32::from(b'0'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'9'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, byte);
    i32c(func, i32::from(b'0'));
    func.instruction(&Instruction::I32Sub);
    set(func, dst);
    func.instruction(&Instruction::Else);
    get(func, byte);
    i32c(func, i32::from(b'a'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'f'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, byte);
    i32c(func, i32::from(b'a') - 10);
    func.instruction(&Instruction::I32Sub);
    set(func, dst);
    func.instruction(&Instruction::Else);
    get(func, byte);
    i32c(func, i32::from(b'A'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'F'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, byte);
    i32c(func, i32::from(b'A') - 10);
    func.instruction(&Instruction::I32Sub);
    set(func, dst);
    func.instruction(&Instruction::Else);
    i32c(func, -1);
    set(func, dst);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_hex_decode(src: i32) -> i32`.
pub(super) fn build_hex_decode_function(
    trim_idx: u32,
    bytes_new_idx: u32,
    status: u32,
    message: u32,
    odd_msg: i32,
    non_hex_msg: i32,
) -> Function {
    // param 0 = src; locals: 1=trimmed, 2=len, 3=i, 4=dst, 5=hi, 6=lo
    const TRIMMED: u32 = 1;
    const LEN: u32 = 2;
    const I: u32 = 3;
    const DST: u32 = 4;
    const HI: u32 = 5;
    const LO: u32 = 6;

    let mut func = Function::new([(6, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::Call(trim_idx));
    set(&mut func, TRIMMED);
    get(&mut func, TRIMMED);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);

    get(&mut func, LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, odd_msg);
    func.instruction(&Instruction::End);

    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32DivU);
    func.instruction(&Instruction::Call(bytes_new_idx));
    set(&mut func, DST);

    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeU);
    func.instruction(&Instruction::BrIf(1));

    u8_load(&mut func, TRIMMED, I);
    set(&mut func, LO);
    hex_digit(&mut func, LO, HI);
    get(&mut func, HI);
    i32c(&mut func, -1);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, non_hex_msg);
    func.instruction(&Instruction::End);

    get(&mut func, TRIMMED);
    get(&mut func, I);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 5,
        align: 0,
        memory_index: 0,
    }));
    set(&mut func, LO);
    hex_digit(&mut func, LO, LO);
    get(&mut func, LO);
    i32c(&mut func, -1);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(&mut func, status, message, non_hex_msg);
    func.instruction(&Instruction::End);

    // Address is `dst + i / 2`: each pair writes one byte.
    get(&mut func, DST);
    get(&mut func, I);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32DivU);
    func.instruction(&Instruction::I32Add);
    get(&mut func, HI);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Shl);
    get(&mut func, LO);
    func.instruction(&Instruction::I32Or);
    commit_u8(&mut func);

    get(&mut func, I);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, DST);
    func.instruction(&Instruction::End);
    func
}

// The failure texts canon spells for this module. They are interned once by the
// compiler and passed to the helpers as pointers, so the runtime carries the
// same wording the VM prints.
pub(super) const INVALID_UTF8_PREFIX: &str = "invalid utf-8: ";
pub(super) const UTF8_SEQUENCE_PREFIX: &str = "invalid utf-8 sequence of ";
pub(super) const UTF8_SEQUENCE_SUFFIX: &str = " bytes from index ";
pub(super) const UTF8_INCOMPLETE_PREFIX: &str = "incomplete utf-8 byte sequence from index ";
pub(super) const UTF8_NOT_VALID: &str = "bytes are not valid UTF-8";
pub(super) const BASE64_PADDING: &str = "invalid base64 padding";
pub(super) const BASE64_CHARACTER: &str = "invalid base64 character";
pub(super) const BASE64_BITS: &str = "invalid base64 bits";
pub(super) const HEX_ODD_LENGTH: &str = "hex string must have an even number of characters";
pub(super) const HEX_NON_DIGIT: &str = "non-hexadecimal character";

/// Emits the base64 alphabet/decode tables at `base` and answers their address
/// together with the next free offset.
pub(super) fn embed_tables(emitter: &mut crate::emitter::WasmEmitter, base: i32) -> (i32, i32) {
    let offset = (base + 7) & !7;
    emitter.add_data_segment(0, offset, tables());
    (offset, offset + 384)
}
