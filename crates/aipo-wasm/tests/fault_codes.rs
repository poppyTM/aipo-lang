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

fn compile_error(source_code: &str) -> String {
    let source = Source::new(SourceId::next(), "test.aipo", source_code);
    let (ast, diagnostics) = parse(&source);
    assert!(diagnostics.is_empty(), "parse diagnostics: {diagnostics:?}");
    let hir = lower(ast);
    compile_hir(&hir)
        .expect_err("compilation must be refused")
        .to_string()
}

/// Runs a program that is expected to raise, keeping what it printed first.
fn run_capturing_output(source_code: &str) -> (String, String) {
    let source = Source::new(SourceId::next(), "test.aipo", source_code);
    let (ast, diagnostics) = parse(&source);
    assert!(diagnostics.is_empty(), "parse diagnostics: {diagnostics:?}");
    let hir = lower(ast);
    let bytes = compile_hir(&hir).expect("compilation to Wasm succeeds");
    let mut output = Vec::new();
    let error = execute_wasm_with_options(&bytes, &mut output, WasmExecutionOptions::default())
        .expect_err("program must raise")
        .to_string();
    (error, String::from_utf8_lossy(&output).into_owned())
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
fn interface_contract_refuses_a_struct_without_the_operation() {
    let source = r#"
interface Drawable {
    fn draw(self) -> String
}

struct Circle {
    r
}

Circle:draw(self) -> String {
    return "circle " + String(self.r)
}

struct Blank {
    n
}

fn render(item: Drawable) -> String {
    return item.draw()
}

io.println(render(Circle{r = 3}))
io.println(render(Blank{n = 1}))
"#;
    let error = compile_error(source);
    assert!(error.contains("does not satisfy `Drawable`"), "{error}");
}

#[test]
fn interface_contract_refuses_a_struct_with_the_wrong_arity() {
    let source = r#"
interface Drawable {
    fn draw(self) -> String
}

struct Odd {
    n
}

Odd:draw(self, extra: Int) -> String {
    return "odd " + String(extra)
}

fn render(item: Drawable) -> String {
    return item.draw()
}

io.println(render(Odd{n = 1}))
"#;
    let error = compile_error(source);
    assert!(error.contains("does not satisfy `Drawable`"), "{error}");
}

#[test]
fn interface_contract_accepts_a_conforming_struct() {
    let source = r#"
interface Drawable {
    fn draw(self) -> String
}

struct Circle {
    r
}

Circle:draw(self) -> String {
    return "circle " + String(self.r)
}

fn render(item: Drawable) -> String {
    return item.draw()
}

io.println(render(Circle{r = 3}))
"#;
    assert_eq!(run(source).expect("conforming struct runs"), "circle 3\n");
}

#[test]
fn mutating_the_iterated_collection_is_refused() {
    let source = "let items = [1, 2, 3]\neach item in items {\n    items.add(item)\n}\n";
    let error = compile_error(source);
    assert!(error.contains("mutated inside the loop"), "{error}");
}

#[test]
fn index_assignment_inside_the_iteration_is_refused() {
    let source = "let items = [1, 2, 3]\neach item in items {\n    items[0] = item\n}\n";
    let error = compile_error(source);
    assert!(error.contains("mutated inside the loop"), "{error}");
}

#[test]
fn returning_a_local_that_can_hold_the_wrong_type_is_refused() {
    let source = r#"
fn pick(flag) -> Int {
    var chosen = 1
    if flag {
        chosen = "not an Int"
    }
    return chosen
}

io.println(String(pick(true)))
"#;
    let error = compile_error(source);
    assert!(
        error.contains("return contract violation") && error.contains("`chosen`"),
        "{error}"
    );
}

#[test]
fn overwriting_a_local_back_to_the_declared_type_stays_compilable() {
    let source = r#"
fn pick() -> Int {
    var chosen = 1
    chosen = "transient"
    chosen = 2
    return chosen
}

io.println(pick())
"#;
    assert_eq!(run(source).expect("program runs"), "2\n");
}

#[test]
fn awaiting_tasks_that_await_each_other_reports_the_cycle() {
    let source = r#"
var first_holder = 0
var second_holder = 0

async fn first() {
    let other = await second_holder
    return other
}

async fn second() {
    let other = await first_holder
    return other
}

first_holder = first()
second_holder = second()
let done = await first_holder
io.println(done)
"#;
    let error = run(source).expect_err("must fault");
    assert!(error.contains("AIPO_RT_AWAIT_CYCLE"), "{error}");
}

#[test]
fn pending_failure_is_reported_after_the_program_ends() {
    // The failure is raised in an argument position, so it never becomes the
    // program's value; the runner still has to report it.
    let error = run(r#"io.println(math.clamp(5, 3, 0))"#).expect_err("must fault");
    assert!(error.contains("AIPO_RT_FAILURE_UNCAUGHT"), "{error}");
    assert!(
        error.contains("math.clamp bounds are inverted: 3 > 0"),
        "{error}"
    );

    let error = run(r#"io.println(math.clamp(5.0, 3.5, 0.5))"#).expect_err("must fault");
    assert!(
        error.contains("math.clamp bounds are inverted: 3.5 > 0.5"),
        "{error}"
    );

    let error = run(r#"io.println(math.clamp(1.5, -2.5, -5.0))"#).expect_err("must fault");
    assert!(
        error.contains("math.clamp bounds are inverted: -2.5 > -5"),
        "{error}"
    );
}

#[test]
fn negative_floats_render_their_fraction_digits() {
    // Binding the text first forces the float-to-string helper; printing the
    // conversion directly takes a host shortcut that hid the broken sign and
    // fraction handling for negative values.
    let source = r#"
let a = String(-2.5)
io.println(a)
let b = String(-0.5)
io.println(b)
let c = String(-0.0)
io.println(c)
let d = String(-12.75)
io.println(d)
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "-2.5\n-0.5\n-0.0\n-12.75\n"
    );
}

#[test]
fn division_by_zero_reports_the_vm_code() {
    for source in [
        "io.println(1 / 0)",
        "io.println(0.0 / 0.0)",
        "io.println(7 // 0)",
        "io.println(7 % 0)",
    ] {
        let error = run(source).expect_err("must fault");
        assert!(error.contains("AIPO_RT_DIV_ZERO"), "{source}: {error}");
    }
}

#[test]
fn a_provably_invalid_operand_pair_traps_without_evaluating_it() {
    for source in [
        r#"io.println("a" + 1)"#,
        r#"io.println("a" < 1)"#,
        r#"io.println([1] + 1)"#,
    ] {
        let error = run(source).expect_err("must fault");
        assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{source}: {error}");
    }
}

#[test]
fn an_optional_operand_holding_none_traps() {
    // The pair is valid for the inner type, so the guard is a runtime check on
    // the sentinel rather than a static rejection.
    let error = run("io.println([1].find(2) + 1)").expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");

    let error = run("io.println(none + 1)").expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");

    let error = run("io.println(none < 1)").expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn a_nullable_parameter_keeps_its_pointer_abi() {
    let source = r#"
fn shout(s: String?) -> String {
    return s + "!"
}
io.println(shout("a"))
"#;
    assert_eq!(run(source).expect("a real string runs"), "a!\n");

    let source = r#"
fn shout(s: String?) -> String {
    return s + "!"
}
io.println(shout(none))
"#;
    let error = run(source).expect_err("none faults");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn negative_square_root_is_a_recoverable_failure() {
    let error = run("io.println(math.sqrt(-1.0))").expect_err("must fail");
    assert!(error.contains("AIPO_RT_FAILURE_UNCAUGHT"), "{error}");
    assert!(error.contains("square root of negative"), "{error}");

    let source = "io.println(math.sqrt(-1.0) or_else 0.0)";
    assert_eq!(run(source).expect("or_else recovers"), "0.0\n");
}

#[test]
fn a_failure_stops_the_program_at_the_statement_that_raised_it() {
    // The binding is a module global, so it took the early-exit path that used
    // to skip the statement-boundary guard: the program printed the zero
    // placeholder and the following line before reporting the failure.
    let source = r#"
fn risky(x: Int) -> Int {
    if x < 0 { fail "neg" }
    return x
}

let value = risky(-1)
io.println(value)
io.println("after")
"#;
    let (error, output) = run_capturing_output(source);
    assert!(error.contains("uncaught failure: neg"), "{error}");
    assert_eq!(output, "", "no statement after the failure may run");
}

#[test]
fn bytes_decode_reports_the_vm_invalid_utf8_wording() {
    // A bad continuation byte reports how many bytes formed the invalid
    // sequence and where it started, exactly as `std::str::Utf8Error` words it.
    let source = r#"
var b = Bytes(4)
b.write_u8(0, 0x41)
b.write_u8(1, 0xE2)
b.write_u8(2, 0x82)
b.write_u8(3, 0x41)
io.println(b.decode())
"#;
    let error = run(source).expect_err("must fail");
    assert!(error.contains("AIPO_RT_FAILURE_UNCAUGHT"), "{error}");
    assert!(
        error.contains("invalid utf-8: invalid utf-8 sequence of 2 bytes from index 1"),
        "{error}"
    );

    // A sequence cut short by the end of the buffer has no invalid length to
    // report; canon words that as an incomplete sequence.
    let source = r#"
var b = Bytes(3)
b.write_u8(0, 0x41)
b.write_u8(1, 0xE2)
b.write_u8(2, 0x82)
io.println(b.decode())
"#;
    let error = run(source).expect_err("must fail");
    assert!(
        error.contains("incomplete utf-8 byte sequence from index 1"),
        "{error}"
    );
}

#[test]
fn decoded_text_and_encoded_bytes_do_not_alias_their_source() {
    // `Bytes` is mutable and by value: decoding copies, so a later write must
    // not change text that was already decoded.
    let source = r#"
var b = Bytes(3)
b.write_u8(0, 97)
b.write_u8(1, 98)
b.write_u8(2, 99)
let s = b.decode()
b.write_u8(0, 88)
io.println(s)
io.println(b)
"#;
    assert_eq!(run(source).expect("program runs"), "abc\n<bytes>\n");

    // Encoding copies too: mutating the bytes must not change the source text.
    let source = r#"
let s = "abc"
let b = s.encode()
b.write_u8(0, 88)
io.println(s)
io.println(b)
io.println(s.encode_utf8())
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "abc\n<bytes>\n<bytes>\n"
    );
}

#[test]
fn encoding_module_round_trips_and_recovers_from_bad_input() {
    let source = r#"
io.println(encoding.hex_encode("AB"))
io.println(encoding.base64_encode("hello"))
io.println(encoding.base64url_encode("hello"))
io.println(encoding.utf8_decode(encoding.utf8_encode("oi")))
io.println(encoding.hex_decode("4142"))
io.println(encoding.base64_decode("aGVsbG8="))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "4142\naGVsbG8=\naGVsbG8\noi\n<bytes>\n<bytes>\n"
    );

    // A decoder failure is recoverable, and a same-kind fallback supplies the
    // bytes the primary could not.
    let source = r#"
let x = encoding.hex_decode("zz") or_else encoding.hex_decode("4142")
io.println(x.decode())
let y = encoding.base64_decode("a===") or_else encoding.base64_decode("aGk=")
io.println(y.decode())
"#;
    assert_eq!(run(source).expect("or_else recovers"), "AB\nhi\n");

    for (source, wording) in [
        (
            r#"io.println(encoding.hex_decode("abc"))"#,
            "hex string must have an even number of characters",
        ),
        (
            r#"io.println(encoding.hex_decode("zz"))"#,
            "non-hexadecimal character",
        ),
        (
            r#"io.println(encoding.base64_decode("a==="))"#,
            "invalid base64 padding",
        ),
        (
            r#"io.println(encoding.base64_decode("a!"))"#,
            "invalid base64 character",
        ),
        (
            r#"io.println(encoding.base64_decode("ab"))"#,
            "invalid base64 bits",
        ),
    ] {
        let error = run(source).expect_err("must fail");
        assert!(
            error.contains("AIPO_RT_FAILURE_UNCAUGHT"),
            "{source}: {error}"
        );
        assert!(error.contains(wording), "{source}: {error}");
    }

    let source = r#"
var b = Bytes(1)
b.write_u8(0, 0xFF)
io.println(encoding.utf8_decode(b))
"#;
    let error = run(source).expect_err("must fail");
    assert!(error.contains("bytes are not valid UTF-8"), "{error}");
}

#[test]
fn encoding_rejects_a_statically_wrong_argument() {
    // `encoding.utf8_decode` insists on `Bytes`; a `String` is provably wrong.
    let error = run(r#"io.println(encoding.utf8_decode("oi"))"#).expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn or_else_between_bytes_and_string_is_refused() {
    // The VM lets `Bytes or_else String` yield either handle at runtime. Wasm
    // has no kind tag to tell them apart on print, so the backend refuses
    // instead of printing the fallback as `<bytes>`.
    let error = compile_error(r#"let x = encoding.hex_decode("zz") or_else "fallback""#);
    assert!(error.contains("different types"), "{error}");
}

#[test]
fn a_failure_in_a_captured_compound_assignment_stops_the_closure() {
    let source = r#"
fn risky() -> Int {
    fail "boom"
    return 0
}

fn counter() {
    var n = 0
    return fn () {
        n += risky()
        io.println("side effect")
        return n
    }
}

let bump = counter()
bump()
io.println("after")
"#;
    let (error, output) = run_capturing_output(source);
    assert!(error.contains("uncaught failure: boom"), "{error}");
    assert_eq!(
        output, "",
        "the closure must not continue after the failure"
    );
}

#[test]
fn log_levels_write_the_canon_line() {
    let source = r#"
log.trace("t")
log.debug("d", {"k": 1})
log.info("hi")
log.warning("careful", 42)
log.error("bad", "ctx")
let r = log.info("again")
io.println(r)
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "[TRACE] t\n[DEBUG] d #{k: 1}\n[INFO] hi\n[WARNING] careful {42}\n[ERROR] bad {ctx}\n[INFO] again\nnone\n"
    );
}

#[test]
fn path_helpers_match_canon_normalization() {
    let source = r#"
io.println(path.is_absolute("/a/b"))
io.println(path.is_absolute("C:x"))
io.println(path.normalize("a//b/./c/../d"))
io.println(path.normalize("/../a"))
io.println(path.normalize("../.."))
io.println(path.normalize("C:\\a\\b"))
io.println(path.join("a", "b", "c"))
io.println(path.join(["x", "y"], "z"))
io.println(path.basename("/a/b/c.txt", ".txt"))
io.println(path.dirname("/a/b/c"))
io.println(path.dirname("file"))
io.println(path.ext("/a/b/c.tar.gz"))
io.println(path.ext("/a/.hidden"))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "true\nfalse\na/b/d\n/a\n../..\nC:/a/b\na/b/c\nx/y/z\nc\n/a/b\n.\n.gz\n\n"
    );
}

#[test]
fn binary_module_reads_writes_and_varints_match_canon() {
    let source = r#"
let b = Bytes(8)
binary.write_i16_le(b, 0, 513)
binary.write_u32_be(b, 2, 66051)
io.println(binary.read_i16_le(b, 0))
io.println(binary.read_u32_be(b, 2))
io.println(binary.read_i8(b, -1))
binary.write_f64_le(b, 0, 1.5)
io.println(binary.read_f64_le(b, 0))
let n = binary.write_varint(b, 0, 300)
io.println(n)
io.println(binary.read_varint(b, 0))
io.println(binary.slice(b, -3, 99))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "513\n66051\n0\n1.5\n2\n[300, 2]\n<bytes>\n"
    );

    // Out-of-range values and incomplete varints are recoverable failures,
    // and an out-of-bounds read faults with the VM index code.
    let error =
        run("let b = Bytes(2)\nio.println(binary.write_u8(b, 0, 300))").expect_err("must fail");
    assert!(
        error.contains("value 300 out of range for u8 (0..=255)"),
        "{error}"
    );

    let error =
        run("let b = Bytes(2)\nio.println(binary.read_u32_le(b, 0))").expect_err("must fault");
    assert!(error.contains("AIPO_RT_INDEX_OUT_OF_RANGE"), "{error}");

    let source = "let b = Bytes(10)\nio.println(binary.write_varint(b, 0, -1) or_else 0)";
    assert_eq!(run(source).expect("or_else recovers"), "0\n");
}

#[test]
fn dict_get_distinguishes_none_from_a_stored_zero() {
    let source = r#"
let d = {"a": 0, "b": 5}
io.println(d.get("a"))
io.println(d.get("zz"))
io.println(d.get("b") or_else 9)
io.println(some(d.get("a")))
io.println(some(d.get("zz")))
let x = d.get("zz")
io.println(x)
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "0\nnone\n5\ntrue\nfalse\nnone\n"
    );

    // An absent Float also answers `none`. `or_else` does not substitute it:
    // canon substitutes on failure only, and `none` is a successful value.
    let source = r#"
let d = {"f": 2.5}
io.println(d.get("f"))
io.println(d.get("zz"))
let w = d.get("zz")
io.println(w or_else 9.5)
"#;
    assert_eq!(run(source).expect("program runs"), "2.5\nnone\nnone\n");

    // Operating on the absent value faults like operating on `none`.
    let error = run("let d = {\"a\": 1}\nio.println(d.get(\"zz\") + 1)").expect_err("must fault");
    assert!(error.contains("AIPO_RT_TYPE_MISMATCH"), "{error}");
}

#[test]
fn prelude_copy_same_and_some_match_canon() {
    let source = r#"
let xs = [1, 2, 3]
let ys = copy(xs)
ys.add(4)
io.println(xs)
io.println(ys)
io.println(same(xs, xs))
io.println(same(xs, ys))
io.println(same("a", "a"))
io.println(same(1, 1))
io.println(same(1.5, 1.5))
io.println(some(0))
io.println(some(none))
let d = {"a": 1}
let e = copy(d)
e["b"] = 2
io.println(d)
io.println(e)
let b = Bytes(2)
b.write_u8(0, 65)
let c = copy(b)
c.write_u8(0, 66)
io.println(b.read_u8(0))
io.println(c.read_u8(0))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "[1, 2, 3]\n[1, 2, 3, 4]\ntrue\nfalse\ntrue\ntrue\ntrue\ntrue\nfalse\n#{a: 1}\n#{a: 1, b: 2}\n65\n66\n"
    );
}

#[test]
fn random_sequences_match_the_vm_splitmix64() {
    let source = r#"
let r = random.create(42)
io.println(r)
io.println(r.seed)
io.println(r.int(1, 100))
io.println(r.step)
io.println(r.float())
io.println(r.bool())
io.println(r.choice(["a", "b", "c"]))
io.println(r.shuffle([1, 2, 3, 4]))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "Rng{seed: 42, step: 0}\n42\n63\n1\n0.7415648787718233\ntrue\na\n[3, 4, 2, 1]\n"
    );

    let source = r#"
random.seed(7)
io.println(random.int(1, 6))
io.println(random.float())
io.println(random.bool())
io.println(random.choice([10, 20, 30]))
io.println(random.shuffle([1, 2, 3]))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "5\n0.3898297483912715\nfalse\n10\n[2, 3, 1]\n"
    );

    let error = run("io.println(random.int(5, 1))").expect_err("must fail");
    assert!(error.contains("random.int: min must be <= max"), "{error}");
    let error = run("io.println(random.choice([]))").expect_err("must fail");
    assert!(
        error.contains("random.choice: cannot choose from empty list"),
        "{error}"
    );
}

#[test]
fn url_parse_matches_canon_components() {
    let source = r#"
let u = url.parse("https://user:pw@example.com:8080/a/b?x=1#frag")
io.println(u)
io.println(u.host)
io.println(u.pathname)
io.println(url.parse("http://EXAMPLE.com:80/a/../b"))
io.println(url.parse("mailto:someone@example.com"))
io.println(url.parse("file:///tmp/x.txt"))
io.println(url.parse("https://[::1]:443/x"))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "#{href: https://user:pw@example.com:8080/a/b?x=1#frag, origin: https://example.com:8080, protocol: https:, username: user, password: pw, host: example.com:8080, hostname: example.com, port: 8080, pathname: /a/b, search: ?x=1, hash: #frag}\nexample.com:8080\n/a/b\n#{href: http://example.com/b, origin: http://example.com, protocol: http:, username: , password: , host: example.com, hostname: example.com, port: , pathname: /b, search: , hash: }\n#{href: mailto:someone@example.com, origin: null, protocol: mailto:, username: , password: , host: , hostname: , port: , pathname: someone@example.com, search: , hash: }\n#{href: file:///tmp/x.txt, origin: null, protocol: file:, username: , password: , host: , hostname: , port: , pathname: /tmp/x.txt, search: , hash: }\n#{href: https://[::1]/x, origin: https://[::1], protocol: https:, username: user, password: pw, host: [::1], hostname: [::1], port: , pathname: /x, search: , hash: }\n".replace(", username: user, password: pw, host: [::1]", ", username: , password: , host: [::1]")
    );

    for (source, wording) in [
        (
            "io.println(url.parse(\"\"))",
            "invalid URL: empty URL string",
        ),
        (
            "io.println(url.parse(\"example.com/x\"))",
            "invalid URL: missing scheme: no ':' found",
        ),
        (
            "io.println(url.parse(\"http:example.com\"))",
            "special scheme 'http' requires '//'",
        ),
        (
            "io.println(url.parse(\"http://example.com:abc/\"))",
            "invalid URL: invalid port: 'abc'",
        ),
    ] {
        let error = run(source).expect_err("must fail");
        assert!(
            error.contains("AIPO_RT_FAILURE_UNCAUGHT"),
            "{source}: {error}"
        );
        assert!(error.contains(wording), "{source}: {error}");
    }
}

#[test]
fn json_parse_prints_and_stringifies_like_canon() {
    let source = r#"
let v = json.parse("{\"a\": [1, 2.5, true, null, \"x\"], \"b\": 3}")
io.println(v)
io.println(json.stringify(v))
io.println(json.stringify(v, true))
io.println(json.parse("1e3"))
io.println(json.parse("[1.0, -0.0]"))
io.println(v.a)
io.println(v["b"])
io.println(v.a[1])
io.println(len(v))
io.println(json.stringify({"z": [1, 2]}))
io.println(json.stringify([1.0, 2.5]))
"#;
    assert_eq!(
        run(source).expect("program runs"),
        "#{a: [1, 2.5, true, none, x], b: 3}\n{\"a\": [1, 2.5, true, null, \"x\"], \"b\": 3}\n{\n  \"a\": [\n    1,\n    2.5,\n    true,\n    null,\n    \"x\"\n  ],\n  \"b\": 3\n}\n1000\n[1, 0]\n[1, 2.5, true, none, x]\n3\n2.5\n2\n{\"z\": [1, 2]}\n[1.0, 2.5]\n"
    );
}

#[test]
fn json_parse_errors_carry_serde_wording() {
    for (source, wording) in [
        (
            "io.println(json.parse(\"not\"))",
            "expected ident at line 1 column 2",
        ),
        (
            "io.println(json.parse(\"{\"))",
            "EOF while parsing an object at line 1 column 1",
        ),
        (
            "io.println(json.parse(\"[1,\"))",
            "EOF while parsing a value at line 1 column 3",
        ),
        (
            "io.println(json.parse(\"{\\\"a\\\":}\"))",
            "expected value at line 1 column 6",
        ),
        (
            "io.println(json.parse(\"{\\\"a\\\" 1}\"))",
            "expected `:` at line 1 column 6",
        ),
        (
            "io.println(json.parse(\"[1 2]\"))",
            "expected `,` or `]` at line 1 column 4",
        ),
        (
            "io.println(json.parse(\"\\\"abc\"))",
            "EOF while parsing a string at line 1 column 4",
        ),
        (
            "io.println(json.parse(\"01\"))",
            "invalid number at line 1 column 2",
        ),
        (
            "io.println(json.parse(\"\\\"\\\\q\\\"\"))",
            "invalid escape at line 1 column 3",
        ),
        (
            "io.println(json.parse(\"{\\\"a\\\":1,\\\"a\\\":2}\"))",
            "duplicate object key: 'a' at line 1 column 10",
        ),
        (
            "io.println(json.parse(\"[1,]\"))",
            "trailing comma at line 1 column 4",
        ),
        (
            "io.println(json.parse(\"{\\\"a\\\":1}xyz\"))",
            "trailing characters at line 1 column 8",
        ),
        (
            "io.println(json.parse(\"1e999\"))",
            "number out of range at line 1 column 5",
        ),
    ] {
        let error = run(source).expect_err("must fail");
        assert!(
            error.contains("AIPO_RT_FAILURE_UNCAUGHT"),
            "{source}: {error}"
        );
        assert!(error.contains(wording), "{source}: {error}");
    }
}

#[test]
fn json_stringify_failures_are_recoverable() {
    let error = run("io.println(json.stringify(Bytes(2)))").expect_err("must fail");
    assert!(
        error.contains("json.stringify error: Bytes is not serializable to JSON"),
        "{error}"
    );

    // A cycle through a list-typed element is caught by the active-set
    // guard; a cycle hidden behind an Int element kind has no runtime tag
    // to catch (documented limitation).
    let source = "let xs = [[1]]\nxs.add(xs)\nio.println(json.stringify(xs) or_else \"fallback\")";
    assert_eq!(run(source).expect("or_else recovers"), "fallback\n");
}

#[test]
fn json_accessors_trap_like_canon() {
    let error = run("let v = json.parse(\"{\\\"a\\\": 1}\")\nio.println(v[\"b\"])")
        .expect_err("must fault");
    assert!(error.contains("AIPO_RT_KEY_NOT_FOUND"), "{error}");

    let error = run("let v = json.parse(\"[1, 2]\")\nio.println(v[9])").expect_err("must fault");
    assert!(error.contains("AIPO_RT_INDEX_OUT_OF_RANGE"), "{error}");
}
