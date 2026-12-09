//! `url.parse` helper: the WHATWG-ish parser canon implements, emitting the
//! eleven-component dictionary in canon's key order. Invalid input is a
//! recoverable failure carrying canon's message.

use wasm_encoder::{BlockType, Function, Instruction, MemArg, ValType};

pub(super) const ERR_EMPTY: &str = "invalid URL: empty URL string";
pub(super) const ERR_NO_SCHEME: &str = "invalid URL: missing scheme: no ':' found";
pub(super) const ERR_EMPTY_SCHEME: &str = "invalid URL: empty scheme";
pub(super) const ERR_SCHEME_START: &str = "invalid URL: scheme must start with an ASCII letter";
pub(super) const ERR_SCHEME_CHAR: &str = "invalid URL: invalid character in scheme";
pub(super) const ERR_SPECIAL_PREFIX: &str = "invalid URL: special scheme '";
pub(super) const ERR_SPECIAL_SUFFIX: &str = "' requires '//'";
pub(super) const ERR_IPV6: &str = "invalid URL: unclosed IPv6 bracket";
pub(super) const ERR_PORT_PREFIX: &str = "invalid URL: invalid port: '";
pub(super) const ERR_PORT_SUFFIX: &str = "'";
pub(super) const ERR_NO_HOST: &str = "invalid URL: missing host in special scheme";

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

/// Pushes 1 when local `byte` is an ASCII letter. Consumes nothing.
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

/// Pushes 1 when local `byte` is an ASCII digit.
fn push_is_digit(func: &mut Function, byte: u32) {
    get(func, byte);
    i32c(func, i32::from(b'0'));
    func.instruction(&Instruction::I32GeU);
    get(func, byte);
    i32c(func, i32::from(b'9'));
    func.instruction(&Instruction::I32LeU);
    func.instruction(&Instruction::I32And);
}

/// Sets the failure globals from a static message and returns 0.
fn fail_static(func: &mut Function, status: u32, message: u32, ptr: i32) {
    i32c(func, ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(func, 0);
    func.instruction(&Instruction::Return);
}

/// Emits a forward scan: `found` = first index in `[from, end)` of `ptr`
/// holding `byte_value`, or -1. Uses locals `i`, `b` as scratch.
#[allow(clippy::too_many_arguments)]
fn find_first(
    func: &mut Function,
    ptr: u32,
    from: u32,
    end: u32,
    byte_value: i32,
    found: u32,
    i: u32,
    b: u32,
) {
    get(func, from);
    set(func, i);
    i32c(func, -1);
    set(func, found);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    get(func, end);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, ptr, i);
    set(func, b);
    get(func, b);
    i32c(func, byte_value);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, i);
    set(func, found);
    // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Emits a backward scan: `found` = last index in `[from, end)` of `ptr`
/// holding `byte_value`, or -1.
#[allow(clippy::too_many_arguments)]
fn find_last(
    func: &mut Function,
    ptr: u32,
    from: u32,
    end: u32,
    byte_value: i32,
    found: u32,
    i: u32,
    b: u32,
) {
    get(func, end);
    set(func, i);
    i32c(func, -1);
    set(func, found);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    get(func, from);
    func.instruction(&Instruction::I32LeS);
    func.instruction(&Instruction::BrIf(1));
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Sub);
    set(func, i);
    byte_at(func, ptr, i);
    set(func, b);
    get(func, b);
    i32c(func, byte_value);
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(func, i);
    set(func, found);
    // Depth 2 from inside the If: 0=If, 1=Loop, 2=outer Block.
    func.instruction(&Instruction::Br(2));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_url_normalize_path(ptr: i32) -> i32`: resolves `.`/`..`
/// over `/` segments, always rooted, trailing slash preserved.
pub(super) fn build_url_normalize_path_function(alloc_func_idx: u32) -> Function {
    // param 0 = src; locals: 1=len, 2=trailing, 3=i, 4=out, 5=out_len,
    // 6=stack, 7=count, 8=seg_start, 9=seg_len, 10=k, 11=j, 12=top_start,
    // 13=top_len, 14=b, 15=tmp
    const LEN: u32 = 1;
    const TRAILING: u32 = 2;
    const I: u32 = 3;
    const OUT: u32 = 4;
    const OUT_LEN: u32 = 5;
    const STACK: u32 = 6;
    const COUNT: u32 = 7;
    const SEG_START: u32 = 8;
    const SEG_LEN: u32 = 9;
    const K: u32 = 10;
    const J: u32 = 11;
    const TOP_START: u32 = 12;
    const TOP_LEN: u32 = 13;
    const B: u32 = 14;
    const TMP: u32 = 15;

    let mut func = Function::new([(15, ValType::I32)]);
    len_of(&mut func, 0);
    set(&mut func, LEN);
    // trailing = len == 0 || last byte == '/'
    get(&mut func, LEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, TRAILING);
    func.instruction(&Instruction::Else);
    get(&mut func, LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    set(&mut func, TRAILING);
    func.instruction(&Instruction::End);

    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, STACK);
    i32c(&mut func, 0);
    set(&mut func, COUNT);
    i32c(&mut func, 0);
    set(&mut func, I);

    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    // Skip separators.
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, 0, I);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    set(&mut func, SEG_START);
    // Scan the segment.
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, 0, I);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, I);
    get(&mut func, SEG_START);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, SEG_LEN);

    // handled in B: "." drops, ".." pops (never pushed).
    i32c(&mut func, 0);
    set(&mut func, B);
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
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COUNT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COUNT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, COUNT);
    func.instruction(&Instruction::End);
    i32c(&mut func, 1);
    set(&mut func, B);
    func.instruction(&Instruction::End);

    get(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, STACK);
    get(&mut func, COUNT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    get(&mut func, SEG_START);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, STACK);
    get(&mut func, COUNT);
    i32c(&mut func, 8);
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    get(&mut func, SEG_LEN);
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 4,
        align: 2,
        memory_index: 0,
    }));
    get(&mut func, COUNT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, COUNT);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, LEN);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Mul);
    i32c(&mut func, 16);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(alloc_func_idx));
    set(&mut func, OUT);
    // leading '/'
    get(&mut func, OUT);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    i32c(&mut func, 1);
    set(&mut func, OUT_LEN);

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
    get(&mut func, OUT);
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Add);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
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
    get(&mut func, OUT);
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Add);
    get(&mut func, TOP_START);
    get(&mut func, J);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, 0);
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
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
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, TMP);
    byte_at_stack(&mut func, OUT);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, OUT);
    get(&mut func, OUT_LEN);
    func.instruction(&Instruction::I32Add);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Store8(MemArg {
        offset: 4,
        align: 0,
        memory_index: 0,
    }));
    get(&mut func, OUT_LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, OUT_LEN);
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

/// Sets the failure globals from the built message in `msg` and returns 0.
fn fail_built(func: &mut Function, status: u32, message: u32, msg: u32) {
    get(func, msg);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i32c(func, 0);
    func.instruction(&Instruction::Return);
}

/// Emits canon's port check on the string in local `port`: empty or any
/// non-digit byte fails with the built `invalid port: '<port>'` message.
#[allow(clippy::too_many_arguments)]
fn emit_port_check(
    func: &mut Function,
    port: u32,
    i: u32,
    b: u32,
    msg: u32,
    status: u32,
    message: u32,
    concat_idx: u32,
    prefix_ptr: i32,
    suffix_ptr: i32,
) {
    // fail block (shared shape): builds MSG then fails. Emitted twice inline
    // below by the two exits; a plain Block wraps the whole check so the
    // exits can also just fall through when valid.
    let fail = |func: &mut Function| {
        i32c(func, prefix_ptr);
        get(func, port);
        func.instruction(&Instruction::Call(concat_idx));
        set(func, msg);
        get(func, msg);
        i32c(func, suffix_ptr);
        func.instruction(&Instruction::Call(concat_idx));
        set(func, msg);
        fail_built(func, status, message, msg);
    };
    len_of(func, port);
    set(func, i);
    get(func, i);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(func);
    func.instruction(&Instruction::End);
    i32c(func, 0);
    set(func, i);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(func, i);
    len_of(func, port);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(func, port, i);
    set(func, b);
    push_is_digit(func, b);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail(func);
    func.instruction(&Instruction::End);
    get(func, i);
    i32c(func, 1);
    func.instruction(&Instruction::I32Add);
    set(func, i);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Builds `__aipo_url_parse(text: i32) -> i32`: the component dict, or 0 with
/// the failure globals set. Locals mirror the Rust parser's variables:
/// 1 W, 2 WLEN, 3 COLON, 4 SCHEME, 5 PROTOCOL, 6 SPECIAL, 7 HASAUTH,
/// 8 REST, 9 USER, 10 PASS, 11 HOSTNAME, 12 PORT, 13 HOST, 14 PATHNAME,
/// 15 SEARCH, 16 HASHV, 17 HREF, 18 ORIGIN, 19 DICT, 20 I, 21 FOUND,
/// 22 B, 23 TMP, 24 TMP2, 25 AUTH, 26 HOSTPART, 27 AT, 28 PEND,
/// 29 DEFCOL, 30 ENDV, 31 MSG, 32 AUTHEND, 33 ALEN, 34 USERINFO, 35 ASTART.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_url_parse_function(
    slice_idx: u32,
    concat_idx: u32,
    case_idx: u32,
    str_eq_idx: u32,
    hash_idx: u32,
    dict_new_idx: u32,
    dict_set_idx: u32,
    normalize_path_idx: u32,
    status: u32,
    message: u32,
    empty_ptr: i32,
    colon_ptr: i32,
    slash2_ptr: i32,
    at_ptr: i32,
    null_ptr: i32,
    http_ptr: i32,
    https_ptr: i32,
    ws_ptr: i32,
    wss_ptr: i32,
    ftp_ptr: i32,
    file_ptr: i32,
    port80_ptr: i32,
    port443_ptr: i32,
    port21_ptr: i32,
    err_empty: i32,
    err_no_scheme: i32,
    err_empty_scheme: i32,
    err_scheme_start: i32,
    err_scheme_char: i32,
    err_special_pre: i32,
    err_special_suf: i32,
    err_ipv6: i32,
    err_port_pre: i32,
    err_port_suf: i32,
    err_no_host: i32,
    key_ptrs: [i32; 11],
) -> Function {
    const W: u32 = 1;
    const WLEN: u32 = 2;
    const COLON: u32 = 3;
    const SCHEME: u32 = 4;
    const PROTOCOL: u32 = 5;
    const SPECIAL: u32 = 6;
    const HASAUTH: u32 = 7;
    const REST: u32 = 8;
    const USER: u32 = 9;
    const PASS: u32 = 10;
    const HOSTNAME: u32 = 11;
    const PORT: u32 = 12;
    const HOST: u32 = 13;
    const PATHNAME: u32 = 14;
    const SEARCH: u32 = 15;
    const HASHV: u32 = 16;
    const HREF: u32 = 17;
    const ORIGIN: u32 = 18;
    const DICT: u32 = 19;
    const I: u32 = 20;
    const FOUND: u32 = 21;
    const B: u32 = 22;
    const TMP: u32 = 23;
    const TMP2: u32 = 24;
    const AUTH: u32 = 25;
    const HOSTPART: u32 = 26;
    const AT: u32 = 27;
    const PEND: u32 = 28;
    const DEFCOL: u32 = 29;
    const ENDV: u32 = 30;
    const MSG: u32 = 31;
    const AUTHEND: u32 = 32;
    const ALEN: u32 = 33;
    const USERINFO: u32 = 34;
    const ASTART: u32 = 35;

    let mut func = Function::new([(35, ValType::I32)]);

    // Trim bytes <= ' ' from both ends, then slice the working copy.
    len_of(&mut func, 0);
    set(&mut func, TMP2);
    i32c(&mut func, 0);
    set(&mut func, TMP);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, TMP);
    get(&mut func, TMP2);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, 0, TMP);
    i32c(&mut func, 0x20);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, TMP);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, TMP);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, TMP2);
    get(&mut func, TMP);
    func.instruction(&Instruction::I32LeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, TMP2);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    tee(&mut func, I);
    byte_at_stack(&mut func, 0);
    i32c(&mut func, 0x20);
    func.instruction(&Instruction::I32GtU);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, TMP2);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, TMP2);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    get(&mut func, 0);
    get(&mut func, TMP);
    get(&mut func, TMP2);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, W);
    get(&mut func, TMP2);
    get(&mut func, TMP);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, WLEN);

    get(&mut func, WLEN);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_empty);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    set(&mut func, I);
    find_first(&mut func, W, I, WLEN, i32::from(b':'), FOUND, I, B);
    get(&mut func, FOUND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_no_scheme);
    func.instruction(&Instruction::End);
    get(&mut func, FOUND);
    set(&mut func, COLON);
    get(&mut func, COLON);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_empty_scheme);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    byte_at_stack(&mut func, W);
    set(&mut func, B);
    push_is_alpha(&mut func, B);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_scheme_start);
    func.instruction(&Instruction::End);

    i32c(&mut func, 1);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, COLON);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    byte_at(&mut func, W, I);
    set(&mut func, B);
    push_is_alpha(&mut func, B);
    push_is_digit(&mut func, B);
    func.instruction(&Instruction::I32Or);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'+'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'-'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    get(&mut func, B);
    i32c(&mut func, i32::from(b'.'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_scheme_char);
    func.instruction(&Instruction::End);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    i32c(&mut func, 0);
    set(&mut func, TMP);
    get(&mut func, W);
    i32c(&mut func, 0);
    get(&mut func, COLON);
    func.instruction(&Instruction::Call(slice_idx));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(case_idx));
    set(&mut func, SCHEME);
    get(&mut func, SCHEME);
    i32c(&mut func, colon_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, PROTOCOL);

    i32c(&mut func, 0);
    set(&mut func, SPECIAL);
    for lit in [http_ptr, https_ptr, ws_ptr, wss_ptr, ftp_ptr, file_ptr] {
        get(&mut func, SCHEME);
        i32c(&mut func, lit);
        func.instruction(&Instruction::Call(str_eq_idx));
        func.instruction(&Instruction::If(BlockType::Empty));
        i32c(&mut func, 1);
        set(&mut func, SPECIAL);
        func.instruction(&Instruction::End);
    }

    // has_auth: two slashes right after the scheme colon.
    i32c(&mut func, 0);
    set(&mut func, HASAUTH);
    get(&mut func, WLEN);
    get(&mut func, COLON);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COLON);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, I);
    byte_at_stack(&mut func, W);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COLON);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, I);
    byte_at_stack(&mut func, W);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 1);
    set(&mut func, HASAUTH);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Special non-file schemes require the authority form.
    get(&mut func, SPECIAL);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, SCHEME);
    i32c(&mut func, file_ptr);
    func.instruction(&Instruction::Call(str_eq_idx));
    func.instruction(&Instruction::I32Eqz);
    get(&mut func, HASAUTH);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32And);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, err_special_pre);
    get(&mut func, SCHEME);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    get(&mut func, MSG);
    i32c(&mut func, err_special_suf);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, MSG);
    fail_built(&mut func, status, message, MSG);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    i32c(&mut func, empty_ptr);
    set(&mut func, USER);
    i32c(&mut func, empty_ptr);
    set(&mut func, PASS);
    i32c(&mut func, empty_ptr);
    set(&mut func, HOSTNAME);
    i32c(&mut func, empty_ptr);
    set(&mut func, PORT);
    i32c(&mut func, empty_ptr);
    set(&mut func, HOST);
    get(&mut func, COLON);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, REST);

    get(&mut func, HASAUTH);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, COLON);
    i32c(&mut func, 3);
    func.instruction(&Instruction::I32Add);
    set(&mut func, ASTART);
    get(&mut func, WLEN);
    set(&mut func, AUTHEND);
    for sep in *b"/?#" {
        find_first(&mut func, W, ASTART, WLEN, i32::from(sep), FOUND, I, B);
        get(&mut func, FOUND);
        i32c(&mut func, 0);
        func.instruction(&Instruction::I32GeS);
        func.instruction(&Instruction::If(BlockType::Empty));
        get(&mut func, FOUND);
        get(&mut func, AUTHEND);
        func.instruction(&Instruction::I32LtS);
        func.instruction(&Instruction::If(BlockType::Empty));
        get(&mut func, FOUND);
        set(&mut func, AUTHEND);
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::End);
    }
    get(&mut func, AUTHEND);
    get(&mut func, ASTART);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, ALEN);
    get(&mut func, W);
    get(&mut func, ASTART);
    get(&mut func, AUTHEND);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, AUTH);

    i32c(&mut func, 0);
    set(&mut func, I);
    find_first(&mut func, AUTH, I, ALEN, i32::from(b'@'), AT, I, B);
    i32c(&mut func, empty_ptr);
    set(&mut func, USERINFO);
    get(&mut func, AUTH);
    set(&mut func, HOSTPART);
    get(&mut func, AT);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, AUTH);
    i32c(&mut func, 0);
    get(&mut func, AT);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, USERINFO);
    get(&mut func, AUTH);
    get(&mut func, AT);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, ALEN);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, HOSTPART);
    func.instruction(&Instruction::End);

    // userinfo split on the first ':'.
    len_of(&mut func, USERINFO);
    tee(&mut func, TMP2);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    set(&mut func, I);
    find_first(&mut func, USERINFO, I, TMP2, i32::from(b':'), FOUND, I, B);
    get(&mut func, FOUND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, USERINFO);
    set(&mut func, USER);
    func.instruction(&Instruction::Else);
    get(&mut func, USERINFO);
    i32c(&mut func, 0);
    get(&mut func, FOUND);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, USER);
    get(&mut func, USERINFO);
    get(&mut func, FOUND);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, TMP2);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, PASS);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Host/port split.
    len_of(&mut func, HOSTPART);
    set(&mut func, TMP2);
    get(&mut func, TMP2);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    byte_at_stack(&mut func, HOSTPART);
    i32c(&mut func, i32::from(b'['));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, 0);
    set(&mut func, I);
    find_first(&mut func, HOSTPART, I, TMP2, i32::from(b']'), PEND, I, B);
    get(&mut func, PEND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_ipv6);
    func.instruction(&Instruction::End);
    get(&mut func, HOSTPART);
    i32c(&mut func, 0);
    get(&mut func, PEND);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::Call(slice_idx));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(case_idx));
    set(&mut func, HOSTNAME);
    get(&mut func, PEND);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, TMP2);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, PEND);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    tee(&mut func, I);
    byte_at_stack(&mut func, HOSTPART);
    i32c(&mut func, i32::from(b':'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HOSTPART);
    get(&mut func, PEND);
    i32c(&mut func, 2);
    func.instruction(&Instruction::I32Add);
    get(&mut func, TMP2);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, PORT);
    emit_port_check(
        &mut func,
        PORT,
        I,
        B,
        MSG,
        status,
        message,
        concat_idx,
        err_port_pre,
        err_port_suf,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::Else);
    i32c(&mut func, 0);
    set(&mut func, TMP);
    find_last(
        &mut func,
        HOSTPART,
        TMP,
        TMP2,
        i32::from(b':'),
        DEFCOL,
        I,
        B,
    );
    get(&mut func, DEFCOL);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HOSTPART);
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(case_idx));
    set(&mut func, HOSTNAME);
    func.instruction(&Instruction::Else);
    get(&mut func, HOSTPART);
    i32c(&mut func, 0);
    get(&mut func, DEFCOL);
    func.instruction(&Instruction::Call(slice_idx));
    i32c(&mut func, 0);
    func.instruction(&Instruction::Call(case_idx));
    set(&mut func, HOSTNAME);
    get(&mut func, HOSTPART);
    get(&mut func, DEFCOL);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    get(&mut func, TMP2);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, PORT);
    emit_port_check(
        &mut func,
        PORT,
        I,
        B,
        MSG,
        status,
        message,
        concat_idx,
        err_port_pre,
        err_port_suf,
    );
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Strip a default port.
    i32c(&mut func, empty_ptr);
    set(&mut func, TMP);
    for (lits, def) in [
        ([http_ptr, ws_ptr], port80_ptr),
        ([https_ptr, wss_ptr], port443_ptr),
    ] {
        for lit in lits {
            get(&mut func, SCHEME);
            i32c(&mut func, lit);
            func.instruction(&Instruction::Call(str_eq_idx));
            func.instruction(&Instruction::If(BlockType::Empty));
            i32c(&mut func, def);
            set(&mut func, TMP);
            func.instruction(&Instruction::End);
        }
    }
    get(&mut func, SCHEME);
    i32c(&mut func, ftp_ptr);
    func.instruction(&Instruction::Call(str_eq_idx));
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, port21_ptr);
    set(&mut func, TMP);
    func.instruction(&Instruction::End);
    get(&mut func, PORT);
    get(&mut func, TMP);
    func.instruction(&Instruction::Call(str_eq_idx));
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, empty_ptr);
    set(&mut func, PORT);
    func.instruction(&Instruction::End);

    // Missing host in a special scheme (except file).
    get(&mut func, SPECIAL);
    func.instruction(&Instruction::If(BlockType::Empty));
    len_of(&mut func, HOSTNAME);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, SCHEME);
    i32c(&mut func, file_ptr);
    func.instruction(&Instruction::Call(str_eq_idx));
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    fail_static(&mut func, status, message, err_no_host);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    len_of(&mut func, PORT);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HOSTNAME);
    set(&mut func, HOST);
    func.instruction(&Instruction::Else);
    get(&mut func, HOSTNAME);
    i32c(&mut func, colon_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    get(&mut func, PORT);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HOST);
    func.instruction(&Instruction::End);

    get(&mut func, AUTHEND);
    set(&mut func, REST);
    func.instruction(&Instruction::Else);
    // file: without "//" drops one leading slash from the rest.
    get(&mut func, SCHEME);
    i32c(&mut func, file_ptr);
    func.instruction(&Instruction::Call(str_eq_idx));
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, REST);
    get(&mut func, WLEN);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    byte_at(&mut func, W, REST);
    i32c(&mut func, i32::from(b'/'));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, REST);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, REST);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    // Fragment, then query, then path over [REST, hash).
    find_first(&mut func, W, REST, WLEN, i32::from(b'#'), FOUND, I, B);
    i32c(&mut func, empty_ptr);
    set(&mut func, HASHV);
    get(&mut func, WLEN);
    set(&mut func, ENDV);
    get(&mut func, FOUND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, FOUND);
    set(&mut func, ENDV);
    get(&mut func, W);
    get(&mut func, FOUND);
    get(&mut func, WLEN);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, HASHV);
    func.instruction(&Instruction::End);

    find_first(&mut func, W, REST, ENDV, i32::from(b'?'), FOUND, I, B);
    i32c(&mut func, empty_ptr);
    set(&mut func, SEARCH);
    get(&mut func, ENDV);
    set(&mut func, TMP2);
    get(&mut func, FOUND);
    i32c(&mut func, 0);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, FOUND);
    set(&mut func, TMP2);
    get(&mut func, W);
    get(&mut func, FOUND);
    get(&mut func, ENDV);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, SEARCH);
    func.instruction(&Instruction::End);

    get(&mut func, W);
    get(&mut func, REST);
    get(&mut func, TMP2);
    func.instruction(&Instruction::Call(slice_idx));
    set(&mut func, TMP);
    get(&mut func, SPECIAL);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    get(&mut func, TMP);
    func.instruction(&Instruction::Call(normalize_path_idx));
    func.instruction(&Instruction::Else);
    get(&mut func, TMP);
    func.instruction(&Instruction::End);
    set(&mut func, PATHNAME);

    // Origin: scheme://host for the hierarchical schemes, else "null".
    i32c(&mut func, null_ptr);
    set(&mut func, ORIGIN);
    for lit in [http_ptr, https_ptr, ws_ptr, wss_ptr, ftp_ptr] {
        get(&mut func, SCHEME);
        i32c(&mut func, lit);
        func.instruction(&Instruction::Call(str_eq_idx));
        func.instruction(&Instruction::If(BlockType::Empty));
        get(&mut func, PROTOCOL);
        i32c(&mut func, slash2_ptr);
        func.instruction(&Instruction::Call(concat_idx));
        get(&mut func, HOST);
        func.instruction(&Instruction::Call(concat_idx));
        set(&mut func, ORIGIN);
        func.instruction(&Instruction::End);
    }

    // href = protocol [// [user[:pass]@] host] pathname search hash
    get(&mut func, PROTOCOL);
    set(&mut func, HREF);
    get(&mut func, HASAUTH);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HREF);
    i32c(&mut func, slash2_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HREF);
    len_of(&mut func, USER);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    len_of(&mut func, PASS);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Or);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HREF);
    get(&mut func, USER);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HREF);
    len_of(&mut func, PASS);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    get(&mut func, HREF);
    i32c(&mut func, colon_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    get(&mut func, PASS);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HREF);
    func.instruction(&Instruction::End);
    get(&mut func, HREF);
    i32c(&mut func, at_ptr);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HREF);
    func.instruction(&Instruction::End);
    get(&mut func, HREF);
    get(&mut func, HOST);
    func.instruction(&Instruction::Call(concat_idx));
    set(&mut func, HREF);
    func.instruction(&Instruction::End);
    for part in [PATHNAME, SEARCH, HASHV] {
        get(&mut func, HREF);
        get(&mut func, part);
        func.instruction(&Instruction::Call(concat_idx));
        set(&mut func, HREF);
    }

    i32c(&mut func, 11);
    func.instruction(&Instruction::Call(dict_new_idx));
    set(&mut func, DICT);
    for (key_ptr, val_local) in [
        (key_ptrs[0], HREF),
        (key_ptrs[1], ORIGIN),
        (key_ptrs[2], PROTOCOL),
        (key_ptrs[3], USER),
        (key_ptrs[4], PASS),
        (key_ptrs[5], HOST),
        (key_ptrs[6], HOSTNAME),
        (key_ptrs[7], PORT),
        (key_ptrs[8], PATHNAME),
        (key_ptrs[9], SEARCH),
        (key_ptrs[10], HASHV),
    ] {
        get(&mut func, DICT);
        i32c(&mut func, key_ptr);
        func.instruction(&Instruction::Call(hash_idx));
        i32c(&mut func, key_ptr);
        func.instruction(&Instruction::I64ExtendI32U);
        get(&mut func, val_local);
        func.instruction(&Instruction::I64ExtendI32U);
        func.instruction(&Instruction::Call(dict_set_idx));
        func.instruction(&Instruction::Drop);
    }
    get(&mut func, DICT);
    func.instruction(&Instruction::End);
    func
}
