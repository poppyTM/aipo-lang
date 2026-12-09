//! Deterministic `random` helpers: SplitMix64 word generation over a
//! `(seed, step)` pair. An `Rng` handle here is a two-entry dictionary
//! (`seed`, `step`) tagged with the `Rng` struct kind, so field reads and
//! printing go through the dictionary helpers while the kind keeps the
//! methods on the `random` surface.

use wasm_encoder::{BlockType, Function, Instruction, ValType};

const SPLITMIX_INC: i64 = 0x9e37_79b9_7f4a_7c15u64 as i64;
const SPLITMIX_MUL1: i64 = 0xbf58_476d_1ce4_e5b9u64 as i64;
const SPLITMIX_MUL2: i64 = 0x94d0_49bb_1331_11ebu64 as i64;
/// Step wraps at 2^53, matching canon's mask.
const STEP_MASK: i64 = 0x001F_FFFF_FFFF_FFFF;

pub(super) const INT_RANGE_MESSAGE: &str = "random.int: min must be <= max";
pub(super) const CHOICE_EMPTY_MESSAGE: &str = "random.choice: cannot choose from empty list";
pub(super) const RNG_PRINT_PREFIX: &str = "Rng{seed: ";
pub(super) const RNG_PRINT_MID: &str = ", step: ";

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

/// Builds `__aipo_splitmix64(seed: i64, step: i64) -> i64`, canon's word step.
pub(super) fn build_splitmix64_function() -> Function {
    // params: 0=seed, 1=step; locals: 2=z
    let mut func = Function::new([(1, ValType::I64)]);
    get(&mut func, 0);
    get(&mut func, 1);
    i64c(&mut func, SPLITMIX_INC);
    func.instruction(&Instruction::I64Mul);
    func.instruction(&Instruction::I64Add);
    set(&mut func, 2);
    get(&mut func, 2);
    get(&mut func, 2);
    i64c(&mut func, 30);
    func.instruction(&Instruction::I64ShrU);
    func.instruction(&Instruction::I64Xor);
    i64c(&mut func, SPLITMIX_MUL1);
    func.instruction(&Instruction::I64Mul);
    set(&mut func, 2);
    get(&mut func, 2);
    get(&mut func, 2);
    i64c(&mut func, 27);
    func.instruction(&Instruction::I64ShrU);
    func.instruction(&Instruction::I64Xor);
    i64c(&mut func, SPLITMIX_MUL2);
    func.instruction(&Instruction::I64Mul);
    set(&mut func, 2);
    get(&mut func, 2);
    get(&mut func, 2);
    i64c(&mut func, 31);
    func.instruction(&Instruction::I64ShrU);
    func.instruction(&Instruction::I64Xor);
    func.instruction(&Instruction::End);
    func
}

/// Emits `lookup(dict_local, hash(name_ptr))` leaving the i64 slot.
fn dict_lookup_name(
    func: &mut Function,
    dict_local: u32,
    hash_idx: u32,
    lookup_idx: u32,
    name_ptr: i32,
) {
    get(func, dict_local);
    i32c(func, name_ptr);
    func.instruction(&Instruction::Call(hash_idx));
    func.instruction(&Instruction::Call(lookup_idx));
}

/// Builds `__aipo_rng_next(dict: i32) -> i64`: advances the Rng step and
/// answers the next SplitMix64 word.
pub(super) fn build_rng_next_function(
    splitmix_idx: u32,
    lookup_idx: u32,
    set_idx: u32,
    hash_idx: u32,
    seed_ptr: i32,
    step_ptr: i32,
) -> Function {
    // param 0 = dict; locals: 1=seed, 2=step, 3=word
    let mut func = Function::new([(3, ValType::I64)]);
    dict_lookup_name(&mut func, 0, hash_idx, lookup_idx, seed_ptr);
    set(&mut func, 1);
    dict_lookup_name(&mut func, 0, hash_idx, lookup_idx, step_ptr);
    set(&mut func, 2);
    get(&mut func, 1);
    get(&mut func, 2);
    func.instruction(&Instruction::Call(splitmix_idx));
    set(&mut func, 3);
    get(&mut func, 0);
    i32c(&mut func, step_ptr);
    func.instruction(&Instruction::Call(hash_idx));
    i32c(&mut func, step_ptr);
    func.instruction(&Instruction::I64ExtendI32U);
    get(&mut func, 2);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    i64c(&mut func, STEP_MASK);
    func.instruction(&Instruction::I64And);
    func.instruction(&Instruction::Call(set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, 3);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_rng_next_default() -> i64` over the two generator globals.
pub(super) fn build_rng_next_default_function(
    splitmix_idx: u32,
    seed_global: u32,
    step_global: u32,
) -> Function {
    let mut func = Function::new([(2, ValType::I64)]);
    func.instruction(&Instruction::GlobalGet(seed_global));
    func.instruction(&Instruction::GlobalGet(step_global));
    func.instruction(&Instruction::Call(splitmix_idx));
    set(&mut func, 2);
    func.instruction(&Instruction::GlobalGet(step_global));
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    i64c(&mut func, STEP_MASK);
    func.instruction(&Instruction::I64And);
    func.instruction(&Instruction::GlobalSet(step_global));
    get(&mut func, 2);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_rng_create(seed: i64) -> i32`: the two-entry Rng dict.
pub(super) fn build_rng_create_function(
    dict_new_idx: u32,
    set_idx: u32,
    hash_idx: u32,
    seed_ptr: i32,
    step_ptr: i32,
) -> Function {
    // param 0 = seed; locals: 1=dict
    let mut func = Function::new([(1, ValType::I32)]);
    i32c(&mut func, 2);
    func.instruction(&Instruction::Call(dict_new_idx));
    set(&mut func, 1);
    get(&mut func, 1);
    i32c(&mut func, seed_ptr);
    func.instruction(&Instruction::Call(hash_idx));
    i32c(&mut func, seed_ptr);
    func.instruction(&Instruction::I64ExtendI32U);
    get(&mut func, 0);
    func.instruction(&Instruction::Call(set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, 1);
    i32c(&mut func, step_ptr);
    func.instruction(&Instruction::Call(hash_idx));
    i32c(&mut func, step_ptr);
    func.instruction(&Instruction::I64ExtendI32U);
    i64c(&mut func, 0);
    func.instruction(&Instruction::Call(set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, 1);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_rng_int(word: i64, min: i64, max: i64) -> i64`.
pub(super) fn build_rng_int_function(status: u32, message: u32, range_msg_ptr: i32) -> Function {
    let mut func = Function::new([]);
    get(&mut func, 1);
    get(&mut func, 2);
    func.instruction(&Instruction::I64GtS);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, range_msg_ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i64c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    get(&mut func, 2);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
    get(&mut func, 1);
    func.instruction(&Instruction::Else);
    get(&mut func, 1);
    get(&mut func, 0);
    get(&mut func, 2);
    get(&mut func, 1);
    func.instruction(&Instruction::I64Sub);
    i64c(&mut func, 1);
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::I64RemU);
    func.instruction(&Instruction::I64Add);
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_rng_choice(word: i64, list: i32) -> i64` (the element slot).
pub(super) fn build_rng_choice_function(
    status: u32,
    message: u32,
    empty_msg_ptr: i32,
    list_len_idx: u32,
    list_get_idx: u32,
) -> Function {
    // params: 0=word, 1=list
    let mut func = Function::new([]);
    get(&mut func, 1);
    func.instruction(&Instruction::Call(list_len_idx));
    i64c(&mut func, 0);
    func.instruction(&Instruction::I64Eq);
    func.instruction(&Instruction::If(BlockType::Empty));
    i32c(&mut func, empty_msg_ptr);
    func.instruction(&Instruction::GlobalSet(message));
    i32c(&mut func, 1);
    func.instruction(&Instruction::GlobalSet(status));
    i64c(&mut func, 0);
    func.instruction(&Instruction::Return);
    func.instruction(&Instruction::End);
    get(&mut func, 1);
    get(&mut func, 0);
    get(&mut func, 1);
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::I64RemU);
    func.instruction(&Instruction::I32WrapI64);
    func.instruction(&Instruction::Call(list_get_idx));
    func.instruction(&Instruction::End);
    func
}

/// Builds `__aipo_rng_shuffle(dict: i32, list: i32) -> i32` (a new list).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_rng_shuffle_function(
    next_idx: u32,
    list_new_idx: u32,
    list_set_idx: u32,
    list_len_idx: u32,
    list_get_idx: u32,
) -> Function {
    // params: 0=dict, 1=list; locals: 2=len, 3=dst, 4=i, 5=j, 6=a, 7=b
    const LEN: u32 = 2;
    const DST: u32 = 3;
    const I: u32 = 4;
    const J: u32 = 5;
    const A: u32 = 6;
    const B: u32 = 7;

    let mut func = Function::new([(4, ValType::I32), (2, ValType::I64)]);

    get(&mut func, 1);
    func.instruction(&Instruction::Call(list_len_idx));
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, LEN);
    get(&mut func, LEN);
    func.instruction(&Instruction::Call(list_new_idx));
    set(&mut func, DST);

    i32c(&mut func, 0);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    get(&mut func, LEN);
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, DST);
    get(&mut func, I);
    get(&mut func, 1);
    get(&mut func, I);
    func.instruction(&Instruction::Call(list_get_idx));
    func.instruction(&Instruction::Call(list_set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, LEN);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, I);
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32LtS);
    func.instruction(&Instruction::BrIf(1));
    get(&mut func, 0);
    func.instruction(&Instruction::Call(next_idx));
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I64ExtendI32U);
    func.instruction(&Instruction::I64RemU);
    func.instruction(&Instruction::I32WrapI64);
    set(&mut func, J);
    get(&mut func, DST);
    get(&mut func, I);
    func.instruction(&Instruction::Call(list_get_idx));
    set(&mut func, A);
    get(&mut func, DST);
    get(&mut func, J);
    func.instruction(&Instruction::Call(list_get_idx));
    set(&mut func, B);
    get(&mut func, DST);
    get(&mut func, I);
    get(&mut func, B);
    func.instruction(&Instruction::Call(list_set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, DST);
    get(&mut func, J);
    get(&mut func, A);
    func.instruction(&Instruction::Call(list_set_idx));
    func.instruction(&Instruction::Drop);
    get(&mut func, I);
    i32c(&mut func, 1);
    func.instruction(&Instruction::I32Sub);
    set(&mut func, I);
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);

    get(&mut func, DST);
    func.instruction(&Instruction::End);
    func
}
