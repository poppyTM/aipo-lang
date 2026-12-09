//! JSON helpers: a recursive-descent parser producing tagged node trees, the
//! display renderer (canon `Value` text), the serializer, and node accessors.
//!
//! A node is a 16-byte heap record `[tag: i32][payload: i64]` with tags
//! 0 none, 1 bool, 2 int, 3 float (bits), 4 string (pointer), 5 list
//! (pointer to a list of node pointers), 6 dict (pointer to a string-keyed
//! dict of node pointers). The parser reports serde_json's error wording by
//! computing line/column the same way serde does.

use wasm_encoder::{BlockType, Function, Instruction, MemArg, ValType};

pub(super) const TAG_BOOL: i32 = 1;
pub(super) const TAG_INT: i32 = 2;
pub(super) const TAG_FLOAT: i32 = 3;
pub(super) const TAG_STRING: i32 = 4;
pub(super) const TAG_LIST: i32 = 5;
pub(super) const TAG_DICT: i32 = 6;

const MAX_SAFE: i64 = 9_007_199_254_740_991;

pub(super) const PARSE_PREFIX: &str = "json.parse error: ";
pub(super) const AT_LINE: &str = " at line ";
pub(super) const COLUMN: &str = " column ";
pub(super) const EOF_VALUE: &str = "EOF while parsing a value";
pub(super) const EOF_OBJECT: &str = "EOF while parsing an object";
pub(super) const EOF_LIST: &str = "EOF while parsing a list";
pub(super) const EOF_STRING: &str = "EOF while parsing a string";
pub(super) const EXPECTED_VALUE: &str = "expected value";
pub(super) const EXPECTED_IDENT: &str = "expected ident";
pub(super) const EXPECTED_COLON: &str = "expected `:`";
pub(super) const EXPECTED_COMMA_OR_BRACE: &str = "expected `,` or `}`";
pub(super) const EXPECTED_COMMA_OR_BRACKET: &str = "expected `,` or `]`";
pub(super) const KEY_STRING: &str = "key must be a string";
pub(super) const TRAILING_COMMA: &str = "trailing comma";
pub(super) const TRAILING_CHARS: &str = "trailing characters";
pub(super) const INVALID_NUMBER: &str = "invalid number";
pub(super) const INVALID_ESCAPE: &str = "invalid escape";
pub(super) const CONTROL_CHAR: &str =
    "control character (\\u0000-\\u001F) found while parsing a string";
pub(super) const HEX_END: &str = "unexpected end of hex escape";
pub(super) const LONE_SURROGATE: &str = "lone leading surrogate in hex escape";
pub(super) const DUP_PREFIX: &str = "duplicate object key: '";
pub(super) const DUP_SUFFIX: &str = "'";
pub(super) const STRINGIFY_PREFIX: &str = "json.stringify error: ";
pub(super) const NONFINITE_MESSAGE: &str = "non-finite float cannot be serialized to JSON";
pub(super) const PARSE_NONFINITE_MESSAGE: &str = "number out of range";
pub(super) const CYCLE_MESSAGE: &str = "cyclic value cannot be serialized";
pub(super) const KEYS_PREFIX: &str = "object keys must be strings, got ";
pub(super) const NOT_SERIALIZABLE_SUFFIX: &str = " is not serializable to JSON";

/// Runtime helper indices the JSON builders call.
#[derive(Clone, Copy)]
pub(super) struct JsonHelpers {
    pub alloc: u32,
    pub concat: u32,
    pub int_to_str: u32,
    pub float_to_str: u32,
    pub bool_to_str: u32,
    pub nfc: u32,
    pub list_new: u32,
    pub list_add: u32,
    pub list_len: u32,
    pub list_get: u32,
    pub dict_new: u32,
    pub dict_set: u32,
    pub dict_has: u32,
    pub hash: u32,
    pub status: u32,
    pub message: u32,
}

/// Interned message/punctuation pointers.
#[derive(Clone, Copy)]
pub(super) struct JsonConsts {
    pub parse_prefix: i32,
    pub at_line: i32,
    pub column: i32,
    pub eof_value: i32,
    pub eof_object: i32,
    pub eof_list: i32,
    pub eof_string: i32,
    pub expected_value: i32,
    pub expected_ident: i32,
    pub expected_colon: i32,
    pub expected_comma_brace: i32,
    pub expected_comma_bracket: i32,
    pub key_string: i32,
    pub trailing_comma: i32,
    pub trailing_chars: i32,
    pub invalid_number: i32,
    pub invalid_escape: i32,
    pub control_char: i32,
    pub hex_end: i32,
    pub lone_surrogate: i32,
    pub dup_prefix: i32,
    pub dup_suffix: i32,
    pub stringify_prefix: i32,
    pub nonfinite: i32,
    pub parse_nonfinite: i32,
    pub null_str: i32,
    pub open_list: i32,
    pub close_list: i32,
    pub open_dict: i32,
    pub close_brace: i32,
    pub comma_sep: i32,
    pub colon_sep: i32,
    pub none_str: i32,
    pub empty_str: i32,
    pub empty_list: i32,
    pub empty_dict: i32,
    pub indent2: i32,
    pub nl: i32,
    pub open_brace: i32,
    pub comma_nl: i32,
}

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

fn i64c(func: &mut Function, value: i64) {
    func.instruction(&Instruction::I64Const(value));
}

fn len_of(func: &mut Function, ptr: u32) {
    get(func, ptr);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
}

/// Pushes `ptr[index]` where the index is already on the stack.
fn byte_at_stack(func: &mut Function, ptr: u32) {
    get(func, ptr);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load8U(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
}

fn byte_at(func: &mut Function, ptr: u32, index: u32) {
    get(func, index);
    byte_at_stack(func, ptr);
}

/// Emits serde's failure: builds `<prefix><kind> at line <l> column <c>` from
/// the byte index in `idx` (one past the offending byte; `len` at EOF),
/// stores it in the failure globals, and returns 0 from the function.
/// Scratch locals: `i`, `line`, `col`, `start`, `b`, `msg`.
#[allow(clippy::too_many_arguments)]
fn emit_fail_at(
    func: &mut Function,
    text: u32,
    idx: u32,
    kind_on_stack: impl FnOnce(&mut Function),
    h: &JsonHelpers,
    c: &JsonConsts,
    i: u32,
    line: u32,
    col: u32,
    start: u32,
    b: u32,
    msg: u32,
) {
    i32c(func, 1);
    set(func, line);
    i32c(func, 0);
    set(func, start);
    i32c(func, 0);
    set(func, i);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    get(func, idx);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, text, i);
    set(func, b);
    get(func, b);
    i32c(func, i32::from(b'\n'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, line);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, line);
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, start);
    func.instruction(&Instruction::End);
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(func, idx);
    get(func, start);
    func.instruction(&Instruction::I32Sub);
    set(func, col);

    i32c(func, c.parse_prefix);
    kind_on_stack(func);
    func.instruction(&Instruction::Call(h.concat));
    set(func, msg);
    get(func, msg);
    i32c(func, c.at_line);
    func.instruction(&Instruction::Call(h.concat));
    set(func, msg);
    get(func, msg);
    get(func, line);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(h.int_to_str));
    func.instruction(&Instruction::Call(h.concat));
    set(func, msg);
    get(func, msg);
    i32c(func, c.column);
    func.instruction(&Instruction::Call(h.concat));
    set(func, msg);
    get(func, msg);
    get(func, col);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(h.int_to_str));
    func.instruction(&Instruction::Call(h.concat));
    set(func, msg);
    get(func, msg);
    func.instruction(&Instruction::GlobalSet(h.message));
    i32c(func, 1);
    func.instruction(&Instruction::GlobalSet(h.status));
    i32c(func, 0);
    func.instruction(&Instruction::Return);
}

/// Emits `state.pos = pos`.
fn store_pos(func: &mut Function, state: u32, pos: u32) {
    get(func, state);
    get(func, pos);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 8,
        align: 2,
        memory_index: 0,
    }));
}

/// Emits `pos = state.pos`.
fn load_pos(func: &mut Function, state: u32, pos: u32) {
    get(func, state);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 8,
        align: 2,
        memory_index: 0,
    }));
    set(func, pos);
}

/// Emits the whitespace skip loop over `[pos, len)` of `text`.
fn emit_skip_ws(func: &mut Function, text: u32, len: u32, pos: u32, b: u32) {
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, pos);
    get(func, len);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, text, pos);
    set(func, b);
    get(func, b);
    i32c(func, i32::from(b' '));
    func.instruction(&Instruction::I32Eq);
    get(func, b);
    i32c(func, i32::from(b'\t'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    get(func, b);
    i32c(func, i32::from(b'\n'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    get(func, b);
    i32c(func, i32::from(b'\r'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::BrIf(1));
    get(func, pos);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, pos);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Allocates a node `[tag][payload]`; payload i64 is taken from `payload`.
fn emit_node(func: &mut Function, h: &JsonHelpers, tag: i32, payload: u32, node: u32) {
    i32c(func, 16);
    func.instruction(&Instruction::Call(h.alloc));
    set(func, node);
    get(func, node);
    i32c(func, tag);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(func, node);
    get(func, payload);
    func.instruction(&Instruction::I64Store(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
}

/// Emits `out[outlen++] = value_local` (value from a local).
fn emit_append_byte_val(func: &mut Function, out: u32, outlen: u32, value: u32) {
    get(func, out);
    get(func, outlen);
    func.instruction(&Instruction::I32Add);
    get(func, value);
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    get(func, outlen);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, outlen);
}

/// Emits `out[outlen++] = const_byte`.
fn emit_append_const(func: &mut Function, out: u32, outlen: u32, byte: i32) {
    get(func, out);
    get(func, outlen);
    func.instruction(&Instruction::I32Add);
    i32c(func, byte);
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    get(func, outlen);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, outlen);
}

/// Emits four hex digits from the text at `pos` into `hv`, failing with
/// canon's invalid-escape wording when a digit is not hexadecimal. Digit
/// scratch goes in `digit`/`valid`; the invalid flag lands in `invalid`.
#[allow(clippy::too_many_arguments)]
fn emit_hex4(
    func: &mut Function,
    text: u32,
    len: u32,
    pos: u32,
    hv: u32,
    invalid: u32,
    digit: u32,
    valid: u32,
    i: u32,
    b: u32,
    line: u32,
    col: u32,
    start: u32,
    msg: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
) {
    i32c(func, 0);
    set(func, hv);
    i32c(func, 0);
    set(func, invalid);
    i32c(func, 0);
    set(func, i);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    i32c(func, 4);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(func, pos);
    get(func, len);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        func,
        text,
        len,
        |f| i32c(f, c.eof_string),
        h,
        c,
        i,
        line,
        col,
        start,
        b,
        msg,
    );
    func.instruction(&Instruction::End);
    byte_at(func, text, pos);
    set(func, b);
    get(func, pos);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, pos);
    i32c(func, 0);
    set(func, valid);
    i32c(func, 0);
    set(func, digit);
    get(func, b);
    i32c(func, i32::from(b'0'));
    func.instruction(&Instruction::I32GeU);
    get(func, b);
    i32c(func, i32::from(b'9'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, b);
    i32c(func, i32::from(b'0'));
    func.instruction(&Instruction::I32Sub);
    set(func, digit);
    i32c(func, 1);
    set(func, valid);
    func.instruction(&Instruction::Else);
    get(func, b);
    i32c(func, i32::from(b'a'));
    func.instruction(&Instruction::I32GeU);
    get(func, b);
    i32c(func, i32::from(b'f'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, b);
    i32c(func, i32::from(b'a') - 10);
    func.instruction(&Instruction::I32Sub);
    set(func, digit);
    i32c(func, 1);
    set(func, valid);
    func.instruction(&Instruction::Else);
    get(func, b);
    i32c(func, i32::from(b'A'));
    func.instruction(&Instruction::I32GeU);
    get(func, b);
    i32c(func, i32::from(b'F'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, b);
    i32c(func, i32::from(b'A') - 10);
    func.instruction(&Instruction::I32Sub);
    set(func, digit);
    i32c(func, 1);
    set(func, valid);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(func, valid);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(func, 1);
    set(func, invalid);
    func.instruction(&Instruction::End);
    get(func, hv);
    i32c(func, 16);
    func.instruction(&Instruction::I32Mul);
    get(func, digit);
    func.instruction(&Instruction::I32Add);
    set(func, hv);
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(func, invalid);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        func,
        text,
        pos,
        |f| i32c(f, c.invalid_escape),
        h,
        c,
        i,
        line,
        col,
        start,
        b,
        msg,
    );
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_json_parse_string(state: i32) -> i32`: parses the string at
/// `state.pos` (the opening quote), stores the advanced pos, and answers the
/// NFC-normalized string handle, or 0 with the failure globals set.
pub(super) fn build_json_parse_string_function(h: &JsonHelpers, c: &JsonConsts) -> Function {
    // param 0 = state; locals: 1=text, 2=len, 3=pos, 4=out, 5=outlen, 6=b,
    // 7=cp, 8=i, 9=line, 10=col, 11=msg, 12=start, 13=tmp, 14=hv, 15=e,
    // 16=valid, 17=digit
    const TEXT: u32 = 1;
    const LEN: u32 = 2;
    const POS: u32 = 3;
    const OUT: u32 = 4;
    const OUTLEN: u32 = 5;
    const B: u32 = 6;
    const CP: u32 = 7;
    const I: u32 = 8;
    const LINE: u32 = 9;
    const COL: u32 = 10;
    const MSG: u32 = 11;
    const START: u32 = 12;
    const TMP: u32 = 13;
    const HV: u32 = 14;
    const E: u32 = 15;
    const VALID: u32 = 16;
    const DIGIT: u32 = 17;

    let mut func = Function::new([(17, ValType::I32)]);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TEXT);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);
    load_pos(&mut func, 0, POS);
    get(&mut func, LEN);
    i32c(&mut func, 4);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(h.alloc));
    set(&mut func, OUT);
    i32c(&mut func, 0);
    set(&mut func, OUTLEN);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_string),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'"'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);

    get(&mut func, B);
    i32c(&mut func, 0x20);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.control_char),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);

    get(&mut func, B);
    i32c(&mut func, i32::from(b'\\'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_append_byte_val(&mut func, OUT, OUTLEN, B);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    // Depth 1 from inside the If: back to the loop head (0 would only
    // leave this If and fall into the escape handling below).
    func.instruction(&Instruction::Br(1));
    func.instruction(&Instruction::End);

    // Escape sequence: POS is at the backslash.
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_string),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, E);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);

    get(&mut func, E);
    i32c(&mut func, i32::from(b'u'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_hex4(
        &mut func, TEXT, LEN, POS, HV, TMP, DIGIT, VALID, I, B, LINE, COL, START, MSG, h, c,
    );
    get(&mut func, HV);
    set(&mut func, CP);
    // High surrogate: a low-surrogate escape must follow.
    get(&mut func, CP);
    i32c(&mut func, 0xD800);
    func.instruction(&Instruction::I32GeU);
    get(&mut func, CP);
    i32c(&mut func, 0xDBFF);
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_string),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    i32c(&mut func, i32::from(b'\\'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.hex_end),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, TEXT);
    i32c(&mut func, i32::from(b'u'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.hex_end),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    emit_hex4(
        &mut func, TEXT, LEN, POS, HV, TMP, DIGIT, VALID, I, B, LINE, COL, START, MSG, h, c,
    );
    get(&mut func, HV);
    i32c(&mut func, 0xDC00);
    func.instruction(&Instruction::I32LtU);
    get(&mut func, HV);
    i32c(&mut func, 0xDFFF);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        POS,
        |f| i32c(f, c.lone_surrogate),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, CP);
    i32c(&mut func, 0xD800);
    func.instruction(&Instruction::I32Sub);
    i32c(&mut func, 10);
    func.instruction(&Instruction::I32Shl);
    get(&mut func, HV);
    i32c(&mut func, 0xDC00);
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I32Or);
    i32c(&mut func, 0x10000);
    func.instruction(&Instruction::I32Or);
    set(&mut func, CP);
    func.instruction(&Instruction::End);
    // A lone low surrogate is its own error (checked unless combined above,
    // in which case CP >= 0x10000 and this cannot fire).
    get(&mut func, CP);
    i32c(&mut func, 0xDC00);
    func.instruction(&Instruction::I32GeU);
    get(&mut func, CP);
    i32c(&mut func, 0xDFFF);
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        POS,
        |f| i32c(f, c.lone_surrogate),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    // Append CP as UTF-8.
    get(&mut func, CP);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_append_byte_val(&mut func, OUT, OUTLEN, CP);
    func.instruction(&Instruction::Else);
    get(&mut func, CP);
    i32c(&mut func, 0x800);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, CP);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0xC0);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    func.instruction(&Instruction::Else);
    get(&mut func, CP);
    i32c(&mut func, 0x10000);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, CP);
    i32c(&mut func, 12);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0xE0);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    func.instruction(&Instruction::Else);
    get(&mut func, CP);
    i32c(&mut func, 18);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0xF0);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 12);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32ShrU);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    get(&mut func, CP);
    i32c(&mut func, 0x3F);
    func.instruction(&Instruction::I32And);
    i32c(&mut func, 0x80);
    func.instruction(&Instruction::I32Or);
    set(&mut func, TMP);
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Else);
    // Simple one-byte escapes; anything else is invalid here (pos is already
    // one past the escape character, matching serde's column).
    i32c(&mut func, -1);
    set(&mut func, CP);
    for (esc, decoded) in [
        (b'"', b'"'),
        (b'\\', b'\\'),
        (b'/', b'/'),
        (b'b', 8),
        (b'f', 12),
        (b'n', 10),
        (b'r', 13),
        (b't', 9),
    ] {
        get(&mut func, E);
        i32c(&mut func, i32::from(esc));
        func.instruction(&Instruction::I32Eq);
        func.instruction(&Instruction::If(BlockType::Empty));
        i32c(&mut func, i32::from(decoded));
        set(&mut func, CP);
        func.instruction(&Instruction::End);
    }
    get(&mut func, CP);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        POS,
        |f| i32c(f, c.invalid_escape),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    emit_append_byte_val(&mut func, OUT, OUTLEN, CP);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, OUT);
    get(&mut func, OUTLEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    store_pos(&mut func, 0, POS);
    get(&mut func, OUT);
    func.instruction(&Instruction::Call(h.nfc));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_parse_number(state: i32) -> i32`: canon numbers —
/// safe integers stay Int, everything else becomes Float (integral floats in
/// the safe range collapse back to Int, as canon's visitor does).
pub(super) fn build_json_parse_number_function(h: &JsonHelpers, c: &JsonConsts) -> Function {
    // param 0 = state; locals: 1=text, 2=len, 3=pos, 4=neg, 5=is_float,
    // 6=acc_i, 7=acc_f, 8=frac, 9=expv, 10=exps, 11=ovf, 12=node, 13=digit,
    // 14=tmp, 15=exp10, 16=i, 17=line, 18=col, 19=msg, 20=start, 21=b
    const TEXT: u32 = 1;
    const LEN: u32 = 2;
    const POS: u32 = 3;
    const NEG: u32 = 4;
    const IS_FLOAT: u32 = 5;
    const ACC_I: u32 = 6;
    const ACC_F: u32 = 7;
    const FRAC: u32 = 8;
    const EXPV: u32 = 9;
    const EXPS: u32 = 10;
    const OVF: u32 = 11;
    const NODE: u32 = 12;
    const DIGIT: u32 = 13;
    const TMP: u32 = 14;
    const EXP10: u32 = 15;
    const I: u32 = 16;
    const LINE: u32 = 17;
    const COL: u32 = 18;
    const MSG: u32 = 19;
    const START: u32 = 20;
    const B: u32 = 21;

    let mut func = Function::new([
        (5, ValType::I32),
        (1, ValType::I64),
        (1, ValType::F64),
        (3, ValType::I64),
        (2, ValType::I32),
        (1, ValType::I64),
        (1, ValType::I32),
        (1, ValType::I64),
        (6, ValType::I32),
    ]);

    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TEXT);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);
    load_pos(&mut func, 0, POS);

    i32c(&mut func, 0);
    set(&mut func, NEG);
    i32c(&mut func, 0);
    set(&mut func, IS_FLOAT);
    i64c(&mut func, 0);
    set(&mut func, ACC_I);
    func.instruction(&Instruction::F64Const(0.0.into()));
    set(&mut func, ACC_F);
    i64c(&mut func, 0);
    set(&mut func, FRAC);
    i64c(&mut func, 0);
    set(&mut func, EXPV);
    i64c(&mut func, 1);
    set(&mut func, EXPS);
    i32c(&mut func, 0);
    set(&mut func, OVF);

    byte_at(&mut func, TEXT, POS);
    i32c(&mut func, i32::from(b'-'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, NEG);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::End);

    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);

    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.invalid_number),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);

    // Int part. A leading zero stands alone (a digit after it is invalid).
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32GeU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.invalid_number),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Else);
    // Digit loop for the integer part.
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, DIGIT);
    get(&mut func, ACC_F);
    func.instruction(&Instruction::F64Const(10.0.into()));
    func.instruction(&Instruction::F64Mul);
    get(&mut func, DIGIT);
    func.instruction(&Instruction::F64ConvertI64U);
    func.instruction(&Instruction::F64Add);
    set(&mut func, ACC_F);
    get(&mut func, OVF);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, ACC_I);
    i64c(&mut func, MAX_SAFE / 10);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, OVF);
    func.instruction(&Instruction::Else);
    get(&mut func, ACC_I);
    i64c(&mut func, 10);
    func.instruction(&Instruction::I64Mul);
    get(&mut func, DIGIT);
    func.instruction(&Instruction::I64Add);
    set(&mut func, ACC_I);
    get(&mut func, ACC_I);
    i64c(&mut func, MAX_SAFE);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, OVF);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Fraction.
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    byte_at(&mut func, TEXT, POS);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, IS_FLOAT);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.invalid_number),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, DIGIT);
    get(&mut func, ACC_F);
    func.instruction(&Instruction::F64Const(10.0.into()));
    func.instruction(&Instruction::F64Mul);
    get(&mut func, DIGIT);
    func.instruction(&Instruction::F64ConvertI64U);
    func.instruction(&Instruction::F64Add);
    set(&mut func, ACC_F);
    get(&mut func, FRAC);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    set(&mut func, FRAC);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Exponent.
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'e'));
    func.instruction(&Instruction::I32Eq);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'E'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, IS_FLOAT);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'+'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::End);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'-'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i64c(&mut func, -1);
    set(&mut func, EXPS);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.invalid_number),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32LtU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, DIGIT);
    get(&mut func, EXPV);
    i64c(&mut func, 10);
    func.instruction(&Instruction::I64Mul);
    get(&mut func, DIGIT);
    func.instruction(&Instruction::I64Add);
    set(&mut func, EXPV);
    get(&mut func, EXPV);
    i64c(&mut func, 100_000);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
    i64c(&mut func, 100_000);
    func.instruction(&Instruction::Else);
    get(&mut func, EXPV);
    func.instruction(&Instruction::End);
    set(&mut func, EXPV);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    store_pos(&mut func, 0, POS);

    // Integer path when the token was integral and stayed safe.
    get(&mut func, IS_FLOAT);
    func.instruction(&Instruction::I32Eqz);
    get(&mut func, OVF);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, NEG);
    func.instruction(&Instruction::If(BlockType::Empty));
    i64c(&mut func, 0);
    get(&mut func, ACC_I);
    func.instruction(&Instruction::I64Sub);
    set(&mut func, ACC_I);
    func.instruction(&Instruction::End);
    emit_node(&mut func, h, TAG_INT, ACC_I, NODE);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // Float path: exp10 = exps*expv - frac, applied by binary pow10.
    get(&mut func, EXPS);
    get(&mut func, EXPV);
    func.instruction(&Instruction::I64Mul);
    get(&mut func, FRAC);
    func.instruction(&Instruction::I64Sub);
    set(&mut func, EXP10);
    get(&mut func, NEG);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, ACC_F);
    func.instruction(&Instruction::F64Neg);
    set(&mut func, ACC_F);
    func.instruction(&Instruction::End);
    for k in [256i32, 128, 64, 32, 16, 8, 4, 2, 1] {
        // while exp10 >= k: acc_f *= 10^k; exp10 -= k
        func.instruction(&Instruction::Block(BlockType::Empty));
        func.instruction(&Instruction::Loop(BlockType::Empty));
        get(&mut func, EXP10);
        i64c(&mut func, i64::from(k));
        func.instruction(&Instruction::I64LtS);
        func.instruction(&Instruction::BrIf(1));
        get(&mut func, ACC_F);
        func.instruction(&Instruction::F64Const((10f64).powi(k).into()));
        func.instruction(&Instruction::F64Mul);
        set(&mut func, ACC_F);
        get(&mut func, EXP10);
        i64c(&mut func, i64::from(k));
        func.instruction(&Instruction::I64Sub);
        set(&mut func, EXP10);
        func.instruction(&Instruction::Br(0));
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::End);
        // while exp10 <= -k: acc_f /= 10^k; exp10 += k
        func.instruction(&Instruction::Block(BlockType::Empty));
        func.instruction(&Instruction::Loop(BlockType::Empty));
        get(&mut func, EXP10);
        i64c(&mut func, -i64::from(k));
        func.instruction(&Instruction::I64GtS);
        func.instruction(&Instruction::BrIf(1));
        get(&mut func, ACC_F);
        func.instruction(&Instruction::F64Const((10f64).powi(k).into()));
        func.instruction(&Instruction::F64Div);
        set(&mut func, ACC_F);
        get(&mut func, EXP10);
        i64c(&mut func, i64::from(k));
        func.instruction(&Instruction::I64Add);
        set(&mut func, EXP10);
        func.instruction(&Instruction::Br(0));
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::End);
    }

    // Non-finite results are a serde error in canon.
    get(&mut func, ACC_F);
    func.instruction(&Instruction::I64ReinterpretF64);
    i64c(&mut func, 52);
    func.instruction(&Instruction::I64ShrU);
    i64c(&mut func, 0x7FF);
    func.instruction(&Instruction::I64And);
    i64c(&mut func, 0x7FF);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        POS,
        |f| i32c(f, c.parse_nonfinite),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);

    // Integral floats in the safe range collapse to Int.
    get(&mut func, ACC_F);
    get(&mut func, ACC_F);
    func.instruction(&Instruction::F64Trunc);
    func.instruction(&Instruction::F64Sub);
    func.instruction(&Instruction::F64Const(0.0.into()));
    func.instruction(&Instruction::F64Eq);
    get(&mut func, ACC_F);
    func.instruction(&Instruction::F64Abs);
    func.instruction(&Instruction::F64Const((MAX_SAFE as f64).into()));
    func.instruction(&Instruction::F64Le);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, ACC_F);
    func.instruction(&Instruction::I64TruncF64S);
    set(&mut func, ACC_I);
    emit_node(&mut func, h, TAG_INT, ACC_I, NODE);
    func.instruction(&Instruction::Else);
    get(&mut func, ACC_F);
    func.instruction(&Instruction::I64ReinterpretF64);
    set(&mut func, ACC_I);
    emit_node(&mut func, h, TAG_FLOAT, ACC_I, NODE);
    func.instruction(&Instruction::End);
    get(&mut func, NODE);
    func.instruction(&Instruction::End);
    func
}

/// Emits matching a literal `word` at `pos` (true/false/null): EOF mid-word
/// is the EOF-value error, a mismatching byte is expected-ident.
#[allow(clippy::too_many_arguments)]
fn emit_ident(
    func: &mut Function,
    text: u32,
    len: u32,
    pos: u32,
    word: &[u8],
    tmp: u32,
    i: u32,
    line: u32,
    col: u32,
    start: u32,
    b: u32,
    msg: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
) {
    for (k, &wb) in word.iter().enumerate() {
        get(func, pos);
        i32c(func, k as i32);
        func.instruction(&Instruction::I32Add);
        get(func, len);
        func.instruction(&Instruction::I32GeS);
        func.instruction(&Instruction::If(BlockType::Empty));
        emit_fail_at(
            func,
            text,
            len,
            |f| i32c(f, c.eof_value),
            h,
            c,
            i,
            line,
            col,
            start,
            b,
            msg,
        );
        func.instruction(&Instruction::End);
        get(func, pos);
        i32c(func, k as i32);
        func.instruction(&Instruction::I32Add);
        tee(func, tmp);
        byte_at_stack(func, text);
        i32c(func, i32::from(wb));
        func.instruction(&Instruction::I32Ne);
        func.instruction(&Instruction::If(BlockType::Empty));
        get(func, pos);
        i32c(func, (k + 1) as i32);
        func.instruction(&Instruction::I32Add);
        set(func, tmp);
        emit_fail_at(
            func,
            text,
            tmp,
            |f| i32c(f, c.expected_ident),
            h,
            c,
            i,
            line,
            col,
            start,
            b,
            msg,
        );
        func.instruction(&Instruction::End);
    }
    get(func, pos);
    i32c(func, word.len() as i32);
    func.instruction(&Instruction::I32Add);
    set(func, pos);
}

/// Builds `__aipo_json_parse_value(state) -> i32` (recursive descent).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_json_parse_value_function(
    self_idx: u32,
    string_idx: u32,
    number_idx: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
    none_node_ptr: i32,
) -> Function {
    // param 0 = state; locals: 1=text, 2=len, 3=pos, 4=b, 5=container,
    // 6=key, 7=val, 8=node, 9=after_comma, 10=payload, 11=i, 12=line,
    // 13=col, 14=msg, 15=start, 16=tmp, 17=count
    const TEXT: u32 = 1;
    const LEN: u32 = 2;
    const POS: u32 = 3;
    const B: u32 = 4;
    const CONT: u32 = 5;
    const KEY: u32 = 6;
    const VAL: u32 = 7;
    const NODE: u32 = 8;
    const AFTER: u32 = 9;
    const PAYLOAD: u32 = 10;
    const I: u32 = 11;
    const LINE: u32 = 12;
    const COL: u32 = 13;
    const MSG: u32 = 14;
    const START: u32 = 15;
    const TMP: u32 = 16;

    let mut func = Function::new([(9, ValType::I32), (1, ValType::I64), (7, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TEXT);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);
    load_pos(&mut func, 0, POS);
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);

    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);

    // Object literal.
    get(&mut func, B);
    i32c(&mut func, i32::from(b'{'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(h.dict_new));
    set(&mut func, CONT);
    i32c(&mut func, 0);
    set(&mut func, AFTER);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_object),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'}'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, AFTER);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.trailing_comma),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'"'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.key_string),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    store_pos(&mut func, 0, POS);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(string_idx));
    set(&mut func, KEY);
    load_pos(&mut func, 0, POS);
    get(&mut func, KEY);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // Duplicate key check.
    get(&mut func, CONT);
    get(&mut func, KEY);
    func.instruction(&Instruction::Call(h.hash));
    func.instruction(&Instruction::Call(h.dict_has));
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.dup_prefix);
    get(&mut func, KEY);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, TMP);
    get(&mut func, TMP);
    i32c(&mut func, c.dup_suffix);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        POS,
        |f| get(f, TMP),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_object),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    i32c(&mut func, i32::from(b':'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.expected_colon),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    store_pos(&mut func, 0, POS);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(self_idx));
    set(&mut func, VAL);
    load_pos(&mut func, 0, POS);
    get(&mut func, VAL);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, CONT);
    get(&mut func, KEY);
    func.instruction(&Instruction::Call(h.hash));
    get(&mut func, KEY);
    func.instruction(&Instruction::I64ExtendI32U);
    get(&mut func, VAL);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(h.dict_set));
    func.instruction(&Instruction::Drop);
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_object),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b','));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    i32c(&mut func, 1);
    set(&mut func, AFTER);
    func.instruction(&Instruction::Br(1));
    func.instruction(&Instruction::End);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'}'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.expected_comma_brace),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, CONT);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, PAYLOAD);
    emit_node(&mut func, h, TAG_DICT, PAYLOAD, NODE);
    store_pos(&mut func, 0, POS);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // Array literal.
    get(&mut func, B);
    i32c(&mut func, i32::from(b'['));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(h.list_new));
    set(&mut func, CONT);
    i32c(&mut func, 0);
    set(&mut func, AFTER);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b']'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, AFTER);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.trailing_comma),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    store_pos(&mut func, 0, POS);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(self_idx));
    set(&mut func, VAL);
    load_pos(&mut func, 0, POS);
    get(&mut func, VAL);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, CONT);
    get(&mut func, VAL);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Call(h.list_add));
    func.instruction(&Instruction::Drop);
    i32c(&mut func, 0);
    set(&mut func, AFTER);
    emit_skip_ws(&mut func, TEXT, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_fail_at(
        &mut func,
        TEXT,
        LEN,
        |f| i32c(f, c.eof_list),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    byte_at(&mut func, TEXT, POS);
    set(&mut func, B);
    get(&mut func, B);
    i32c(&mut func, i32::from(b','));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    i32c(&mut func, 1);
    set(&mut func, AFTER);
    func.instruction(&Instruction::Br(1));
    func.instruction(&Instruction::End);
    get(&mut func, B);
    i32c(&mut func, i32::from(b']'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, POS);
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.expected_comma_bracket),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, CONT);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, PAYLOAD);
    emit_node(&mut func, h, TAG_LIST, PAYLOAD, NODE);
    store_pos(&mut func, 0, POS);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // String literal.
    get(&mut func, B);
    i32c(&mut func, i32::from(b'"'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    store_pos(&mut func, 0, POS);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(string_idx));
    set(&mut func, VAL);
    get(&mut func, VAL);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, VAL);
    func.instruction(&Instruction::I64ExtendI32U);
    set(&mut func, PAYLOAD);
    emit_node(&mut func, h, TAG_STRING, PAYLOAD, NODE);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // true / false / null idents.
    get(&mut func, B);
    i32c(&mut func, i32::from(b't'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_ident(
        &mut func, TEXT, LEN, POS, b"true", TMP, I, LINE, COL, START, B, MSG, h, c,
    );
    i64c(&mut func, 1);
    set(&mut func, PAYLOAD);
    emit_node(&mut func, h, TAG_BOOL, PAYLOAD, NODE);
    store_pos(&mut func, 0, POS);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, B);
    i32c(&mut func, i32::from(b'f'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_ident(
        &mut func, TEXT, LEN, POS, b"false", TMP, I, LINE, COL, START, B, MSG, h, c,
    );
    i64c(&mut func, 0);
    set(&mut func, PAYLOAD);
    emit_node(&mut func, h, TAG_BOOL, PAYLOAD, NODE);
    store_pos(&mut func, 0, POS);
    get(&mut func, NODE);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, B);
    i32c(&mut func, i32::from(b'n'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_ident(
        &mut func, TEXT, LEN, POS, b"null", TMP, I, LINE, COL, START, B, MSG, h, c,
    );
    store_pos(&mut func, 0, POS);
    i32c(&mut func, none_node_ptr);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // Numbers.
    get(&mut func, B);
    i32c(&mut func, i32::from(b'-'));
    func.instruction(&Instruction::I32Eq);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'0'));
    func.instruction(&Instruction::I32GeU);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'9'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    store_pos(&mut func, 0, POS);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(number_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        TEXT,
        TMP,
        |f| i32c(f, c.expected_value),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_parse(text: i32) -> i32`.
pub(super) fn build_json_parse_function(
    value_idx: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
) -> Function {
    // param 0 = text; locals: 1=state, 2=v, 3=pos, 4=i, 5=line, 6=col, 7=msg,
    // 8=start, 9=b, 10=tmp, 11=len
    const STATE: u32 = 1;
    const V: u32 = 2;
    const POS: u32 = 3;
    const I: u32 = 4;
    const LINE: u32 = 5;
    const COL: u32 = 6;
    const MSG: u32 = 7;
    const START: u32 = 8;
    const B: u32 = 9;
    const TMP: u32 = 10;
    const LEN: u32 = 11;

    let mut func = Function::new([(11, ValType::I32)]);
    i32c(&mut func, 12);
    func.instruction(&Instruction::Call(h.alloc));
    set(&mut func, STATE);
    get(&mut func, STATE);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, LEN);
    get(&mut func, STATE);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, STATE);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 8,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, STATE);
    func.instruction(&Instruction::Call(value_idx));
    set(&mut func, V);
    get(&mut func, V);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    load_pos(&mut func, STATE, POS);
    emit_skip_ws(&mut func, 0, LEN, POS, B);
    get(&mut func, POS);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, POS);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    emit_fail_at(
        &mut func,
        0,
        TMP,
        |f| i32c(f, c.trailing_chars),
        h,
        c,
        I,
        LINE,
        COL,
        START,
        B,
        MSG,
    );
    func.instruction(&Instruction::End);
    get(&mut func, V);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_display(node) -> i32`: canon's `Value` text form
/// (`#{k: v}` dicts, `[a, b]` lists, bare strings, `none`).
pub(super) fn build_json_display_function(
    self_idx: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
) -> Function {
    // param 0 = node; locals: 1=tag, 2=payload(i64), 3=out, 4=i, 5=len,
    // 6=child, 7=key, 8=count, 9=dict
    const TAG: u32 = 1;
    const PAYLOAD: u32 = 2;
    const OUT: u32 = 3;
    const I: u32 = 4;
    const LENL: u32 = 5;
    const CHILD: u32 = 6;
    const KEY: u32 = 7;
    const COUNT: u32 = 8;
    const DICT: u32 = 9;

    let mut func = Function::new([(1, ValType::I32), (1, ValType::I64), (7, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TAG);
    get(&mut func, 0);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    set(&mut func, PAYLOAD);

    // tag 0: none
    get(&mut func, TAG);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.none_str);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 1: bool
    get(&mut func, TAG);
    i32c(&mut func, TAG_BOOL);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(h.bool_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 2: int
    get(&mut func, TAG);
    i32c(&mut func, TAG_INT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::Call(h.int_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 3: float
    get(&mut func, TAG);
    i32c(&mut func, TAG_FLOAT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::F64ReinterpretI64);
    func.instruction(&Instruction::Call(h.float_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 4: string payload is the handle itself
    get(&mut func, TAG);
    i32c(&mut func, TAG_STRING);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 5: list
    get(&mut func, TAG);
    i32c(&mut func, TAG_LIST);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.open_list);
    set(&mut func, OUT);
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(h.list_len));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, LENL);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LENL);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.comma_sep);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    get(&mut func, I);
    func.instruction(&Instruction::Call(h.list_get));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, CHILD);
    get(&mut func, OUT);
    get(&mut func, CHILD);
    func.instruction(&Instruction::Call(self_idx));
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    i32c(&mut func, c.close_list);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 6: dict (raw entries: hash@0, key@8, value@16)
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, DICT);
    i32c(&mut func, c.open_dict);
    set(&mut func, OUT);
    get(&mut func, DICT);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, COUNT);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.comma_sep);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, DICT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Add);
    get(&mut func, I);
    i32c(&mut func, 24);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, KEY);
    get(&mut func, DICT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Add);
    get(&mut func, I);
    i32c(&mut func, 24);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 16,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, CHILD);
    get(&mut func, OUT);
    get(&mut func, KEY);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, OUT);
    i32c(&mut func, c.colon_sep);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, OUT);
    get(&mut func, CHILD);
    func.instruction(&Instruction::Call(self_idx));
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    i32c(&mut func, c.close_brace);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_escape(text: i32) -> i32`: the serde-quoted string.
pub(super) fn build_json_escape_function(h: &JsonHelpers) -> Function {
    // param 0 = text; locals: 1=len, 2=out, 3=outlen, 4=i, 5=b, 6=tmp, 7=hi
    const LEN: u32 = 1;
    const OUT: u32 = 2;
    const OUTLEN: u32 = 3;
    const I: u32 = 4;
    const B: u32 = 5;
    const TMP: u32 = 6;
    const HI: u32 = 7;

    let mut func = Function::new([(7, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);
    get(&mut func, LEN);
    i32c(&mut func, 6);
    func.instruction(&Instruction::I32Mul);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(h.alloc));
    set(&mut func, OUT);
    i32c(&mut func, 0);
    set(&mut func, OUTLEN);
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'"'));
    i32c(&mut func, 0);
    set(&mut func, I);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, 0, I);
    set(&mut func, B);
    // Escapes with a one-letter form.
    i32c(&mut func, -1);
    set(&mut func, TMP);
    for (esc, decoded) in [
        (b'"', b'"'),
        (b'\\', b'\\'),
        (8, b'b'),
        (12, b'f'),
        (10, b'n'),
        (13, b'r'),
        (9, b't'),
    ] {
        get(&mut func, B);
        i32c(&mut func, i32::from(esc));
        func.instruction(&Instruction::I32Eq);
        func.instruction(&Instruction::If(BlockType::Empty));
        i32c(&mut func, i32::from(decoded));
        set(&mut func, TMP);
        func.instruction(&Instruction::End);
    }
    get(&mut func, TMP);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'\\'));
    emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    func.instruction(&Instruction::Else);
    get(&mut func, B);
    i32c(&mut func, 0x20);
    func.instruction(&Instruction::I32LtU);
    func.instruction(&Instruction::If(BlockType::Empty));
    // \u00XX with lowercase hex.
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'\\'));
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'u'));
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'0'));
    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'0'));
    for shift in [4, 0] {
        get(&mut func, B);
        i32c(&mut func, shift);
        func.instruction(&Instruction::I32ShrU);
        i32c(&mut func, 0xF);
        func.instruction(&Instruction::I32And);
        set(&mut func, HI);
        get(&mut func, HI);
        i32c(&mut func, 9);
        func.instruction(&Instruction::I32GtU);
        i32c(&mut func, 39);
        func.instruction(&Instruction::I32Mul);
        get(&mut func, HI);
        func.instruction(&Instruction::I32Add);
        i32c(&mut func, i32::from(b'0'));
        func.instruction(&Instruction::I32Add);
        set(&mut func, TMP);
        emit_append_byte_val(&mut func, OUT, OUTLEN, TMP);
    }
    func.instruction(&Instruction::Else);
    emit_append_byte_val(&mut func, OUT, OUTLEN, B);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    emit_append_const(&mut func, OUT, OUTLEN, i32::from(b'"'));
    get(&mut func, OUT);
    get(&mut func, OUTLEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, OUT);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_stringify(node, pretty, depth) -> i32` (recursive).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_json_stringify_function(
    self_idx: u32,
    escape_idx: u32,
    h: &JsonHelpers,
    c: &JsonConsts,
) -> Function {
    // params: 0=node, 1=pretty, 2=depth; locals: 3=tag, 4=payload(i64),
    // 5=out, 6=i, 7=len, 8=child, 9=key, 10=count, 11=dict, 12=indent
    const TAG: u32 = 3;
    const PAYLOAD: u32 = 4;
    const OUT: u32 = 5;
    const I: u32 = 6;
    const LENL: u32 = 7;
    const CHILD: u32 = 8;
    const KEY: u32 = 9;
    const COUNT: u32 = 10;
    const DICT: u32 = 11;
    const INDENT: u32 = 12;

    let mut func = Function::new([(1, ValType::I32), (1, ValType::I64), (8, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, TAG);
    get(&mut func, 0);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    set(&mut func, PAYLOAD);

    // Indent string for pretty children: "  " * (depth + 1), built lazily
    // per container below via a small loop into INDENT each time.
    // tag 0
    get(&mut func, TAG);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.null_str);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 1
    get(&mut func, TAG);
    i32c(&mut func, TAG_BOOL);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(h.bool_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 2
    get(&mut func, TAG);
    i32c(&mut func, TAG_INT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::Call(h.int_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 3: non-finite fails like canon.
    get(&mut func, TAG);
    i32c(&mut func, TAG_FLOAT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    i64c(&mut func, 52);
    func.instruction(&Instruction::I64ShrU);
    i64c(&mut func, 0x7FF);
    func.instruction(&Instruction::I64And);
    i64c(&mut func, 0x7FF);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.stringify_prefix);
    i32c(&mut func, c.nonfinite);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::GlobalSet(h.message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(h.status));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::F64ReinterpretI64);
    func.instruction(&Instruction::Call(h.float_to_str));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    // tag 4: escaped string
    get(&mut func, TAG);
    i32c(&mut func, TAG_STRING);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(escape_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // Containers share the pretty scaffolding. Emit indent(depth+1) into
    // INDENT and after each element in pretty mode.
    i32c(&mut func, c.empty_str);
    set(&mut func, INDENT);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, 2);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, INDENT);
    i32c(&mut func, c.indent2);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, INDENT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // tag 5: list
    get(&mut func, TAG);
    i32c(&mut func, TAG_LIST);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(h.list_len));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, LENL);
    get(&mut func, LENL);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.empty_list);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    i32c(&mut func, c.open_list);
    set(&mut func, OUT);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.nl);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LENL);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    get(&mut func, OUT);
    i32c(&mut func, c.comma_nl);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::Else);
    get(&mut func, OUT);
    i32c(&mut func, c.comma_sep);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::End);
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    get(&mut func, INDENT);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    get(&mut func, I);
    func.instruction(&Instruction::Call(h.list_get));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, CHILD);
    get(&mut func, OUT);
    get(&mut func, CHILD);
    get(&mut func, 1);
    get(&mut func, 2);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(self_idx));
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.nl);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    // depth indent
    i32c(&mut func, c.empty_str);
    set(&mut func, INDENT);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, 2);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, INDENT);
    i32c(&mut func, c.indent2);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, INDENT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    get(&mut func, INDENT);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    i32c(&mut func, c.close_list);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);

    // tag 6: dict
    get(&mut func, PAYLOAD);
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, DICT);
    get(&mut func, DICT);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, COUNT);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, c.empty_dict);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    i32c(&mut func, c.open_brace);
    set(&mut func, OUT);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.nl);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    get(&mut func, OUT);
    i32c(&mut func, c.comma_nl);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::Else);
    get(&mut func, OUT);
    i32c(&mut func, c.comma_sep);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::End);
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    get(&mut func, INDENT);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, DICT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Add);
    get(&mut func, I);
    i32c(&mut func, 24);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, KEY);
    get(&mut func, DICT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Add);
    get(&mut func, I);
    i32c(&mut func, 24);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 16,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, CHILD);
    get(&mut func, OUT);
    get(&mut func, KEY);
    func.instruction(&Instruction::Call(escape_idx));
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, OUT);
    i32c(&mut func, c.colon_sep);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, OUT);
    get(&mut func, CHILD);
    get(&mut func, 1);
    get(&mut func, 2);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(self_idx));
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    i32c(&mut func, c.nl);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    i32c(&mut func, c.empty_str);
    set(&mut func, INDENT);
    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, 2);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, INDENT);
    i32c(&mut func, c.indent2);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, INDENT);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    get(&mut func, INDENT);
    func.instruction(&Instruction::Call(h.concat));
    set(&mut func, OUT);
    func.instruction(&Instruction::End);
    get(&mut func, OUT);
    i32c(&mut func, c.close_brace);
    func.instruction(&Instruction::Call(h.concat));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_get(node, key_ptr, hash_idx...) -> i32` for dict nodes.
/// Missing key traps with the key code; a non-dict node traps type mismatch.
pub(super) fn build_json_get_function(hash_idx: u32, lookup_idx: u32, has_idx: u32) -> Function {
    // params: 0=node, 1=key; locals: 2=tag, 3=dict
    let mut func = Function::new([(3, ValType::I32)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, 2);
    get(&mut func, 0);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, 3);
    get(&mut func, 2);
    i32c(&mut func, TAG_DICT);
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_TYPE_MISMATCH);
    func.instruction(&Instruction::End);
    get(&mut func, 3);
    get(&mut func, 1);
    func.instruction(&Instruction::Call(hash_idx));
    func.instruction(&Instruction::Call(has_idx));
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_KEY);
    func.instruction(&Instruction::End);
    get(&mut func, 3);
    get(&mut func, 1);
    func.instruction(&Instruction::Call(hash_idx));
    func.instruction(&Instruction::Call(lookup_idx));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_index(node, idx: i64) -> i32` for list nodes.
pub(super) fn build_json_index_function(list_len_idx: u32, list_get_idx: u32) -> Function {
    // params: 0=node, 1=idx; locals: 2=tag, 3=list, 4=len, 5=at
    let mut func = Function::new([(2, ValType::I32), (2, ValType::I64)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, 2);
    get(&mut func, 0);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, 3);
    get(&mut func, 2);
    i32c(&mut func, TAG_LIST);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    // Dict nodes answer any integer key as missing (canon), everything else
    // is a type mismatch.
    get(&mut func, 2);
    i32c(&mut func, TAG_DICT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_KEY);
    func.instruction(&Instruction::End);
    get(&mut func, 2);
    i32c(&mut func, TAG_DICT);
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_TYPE_MISMATCH);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, 3);
    func.instruction(&Instruction::Call(list_len_idx));
    set(&mut func, 4);
    get(&mut func, 1);
    set(&mut func, 5);
    get(&mut func, 5);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 4);
    get(&mut func, 5);
    func.instruction(&Instruction::I64Add);
    set(&mut func, 5);
    func.instruction(&Instruction::End);
    get(&mut func, 5);
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64LtS);
    get(&mut func, 5);
    get(&mut func, 4);
    func.instruction(&Instruction::I64GeS);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_INDEX);
    func.instruction(&Instruction::End);
    get(&mut func, 3);
    get(&mut func, 5);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_get_idx));
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_json_len(node, str_len_idx, list_len_idx) -> i64`.
pub(super) fn build_json_len_function(str_len_idx: u32, list_len_idx: u32) -> Function {
    // param 0 = node; locals: 1=tag, 2=payload(i64)
    let mut func = Function::new([(1, ValType::I32), (1, ValType::I64)]);
    get(&mut func, 0);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    set(&mut func, 1);
    get(&mut func, 0);
    func.instruction(&Instruction::I64Load(MemArg {
        offset: 8,
        align: 3,
        memory_index: 0,
    }));
    set(&mut func, 2);
    get(&mut func, 1);
    i32c(&mut func, TAG_STRING);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 2);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(str_len_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    i32c(&mut func, TAG_LIST);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 2);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    i32c(&mut func, TAG_DICT);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, 2);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    crate::runtime::emit_trap(&mut func, crate::runtime::PANIC_TYPE_MISMATCH);
    func.instruction(&Instruction::End);
    func
}
