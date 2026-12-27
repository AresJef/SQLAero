"""Self-contained Rust snippets for the shared source scanners."""

import re

import pytest

from tools._rust_lexer import matching_delimiter, rust_code, rust_mask, split_arguments


def assert_coordinates(source: str, code: str) -> None:
    assert len(code) == len(source)
    assert [i for i, char in enumerate(code) if char == "\n"] == [
        i for i, char in enumerate(source) if char == "\n"
    ]


def test_legacy_mask_and_string_offsets() -> None:
    source = r"""fn f<'a>(s: &'a str) { /* "not a string" */ use_it("a\"b", br#"λ"#, c"x", '"', b'"'); }"""
    strings = {-1: "existing"}
    code = rust_code(source, strings)
    assert code == rust_code(source)
    assert code == "fn f<'a>(s: &'a str) {                      use_it(      ,        ,     ,    ,     ); }"
    assert strings == {
        -1: "existing",
        source.index('"a'): r'a\"b',
        source.index('br#'): "λ",
        source.index('c"'): "x",
    }


@pytest.mark.parametrize("literal", [
    'r"/* ( */"', 'r####"x"###\n// λ"####', 'b"\\"}"', 'br#"//"#',
    'c"/*"', 'cr##"a"#\r\nb"##', r"'\''", r"b'\''", r"'\u{1F680}'", r"b'\x22'", "'雪'",
    '/* outer\r\n/* inner */ " */', '// "/* }\r',
])
def test_lexical_boundaries(literal: str) -> None:
    prefix = "fn 測試<'a>(a: &'a str, b: &'static str) { "
    suffix = "\n    live();\r\n}"
    source = prefix + literal + suffix
    expected = prefix + re.sub(r"[^\n]", " ", literal) + suffix
    assert rust_code(source) == rust_mask(source) == expected
    assert_coordinates(source, expected)


def arguments(source: str, prefix: str) -> list[str]:
    code = rust_mask(source, keep_literals=True)
    opening = code.index("(", code.index(prefix) + len(prefix))
    return [source[start:end].strip() for start, end in split_arguments(code, opening)]


def test_nested_arguments_and_literal_only_values() -> None:
    values = [
        'r#"a,)"#', "'}'", 'call::<Vec<(A, B)>, [u8; 2]>(a, b)',
        'move |x: Result<A, B>, y| (x, y)', '|| vec![1, 2]', 'a < b', 'c > d',
        'm! { x, [y, z] }', '<T as Trait<A, B>>::make()', 'a | b', '"last"',
    ]
    source = "dispatch(" + ",\n".join(values) + ",\n)"
    assert arguments(source, "dispatch") == values
    assert arguments("m!(/* empty */)", "m!") == []
    assert arguments("m!(1, 'x')", "m!") == ["1", "'x'"]


def test_balanced_attribute_and_function_pointer() -> None:
    source = '#[outer(nested(a, [b, c]), name = "]")] fn run(f: fn(A, B) -> Result<T, E>, x: [u8; 4]) {}'
    code = rust_mask(source)
    assert matching_delimiter(code, 1) == source.index("] fn")
    assert arguments(source, "outer") == ["nested(a, [b, c])", 'name = "]"']
    assert arguments(source, "fn run") == ["f: fn(A, B) -> Result<T, E>", "x: [u8; 4]"]


@pytest.mark.parametrize("source", ["([)]", "(a, [b]", "(", "x", "", "(x: Vec<T, y)", "(|x, y)"])
def test_invalid_lists_fail_without_partial_results(source: str) -> None:
    with pytest.raises(ValueError):
        split_arguments(source, 0)


def test_test_attributes_only_remove_their_items() -> None:
    hidden = """
#[cfg(/* reason */ test)] mod tests { fn hidden() { nested!({}); } }
#[inline] #[test] fn example<T, U>() where T: Into<U>, U: Copy { assert!(true); }
#[cfg(test)] mod external;
#[cfg(test)] const VALUE: usize = { 1 } + 2;
"""
    live = '#[cfg(not(test))] fn visible() { let s = "#[test]"; }'
    source = hidden + live
    code = rust_mask(source)
    assert_coordinates(source, code)
    assert not code[:len(hidden)].strip()
    assert code[len(hidden):] == rust_code(live)
    assert rust_mask(source, mask_tests=False) == rust_code(source)


def test_conditional_fields_blocks_and_feature_selection() -> None:
    source = """
struct Data { #[cfg(test)] hidden: Result<A, B>, #[cfg(test)] ptr: *const u8, live: usize }
fn run() { #[cfg(test)] { trace(); } emit(); }
#[cfg(any(unix, feature = "internal-probes"))] #[pyfunction] fn probe() {}
#[cfg(feature = "other")] fn keep() {}
"""
    code = rust_mask(source, exclude_cfg=lambda cfg: cfg == 'any(unix, feature = "internal-probes")')
    assert_coordinates(source, code)
    assert code.split() == "struct Data { live: usize } fn run() { emit(); } #[cfg(feature = )] fn keep() {}".split()
    assert "fn probe" in rust_mask(source)


@pytest.mark.parametrize("definition", [
    'macro_rules! build { ($x:expr) => {{ f($x, "}"); }} }',
    'macro_rules! build ( () => { g!([1, 2]); } );',
    'macro_rules! build [ () => { value } ];',
])
def test_macro_definition_boundaries(definition: str) -> None:
    source = "#[macro_export]\n" + definition + "\nbuild!(first, second);"
    assert rust_mask(source) == rust_code(source)
    code = rust_mask(source, mask_macros=True)
    assert_coordinates(source, code)
    assert code.strip() == "build!(first, second);"
    assert not rust_mask("#[cfg(test)] " + definition).strip()


@pytest.mark.parametrize("alias", ["", '#[pyo3(name = "public_name")]'])
def test_public_early_extraction(alias: str) -> None:
    source = f"""#[pyfunction] {alias}
pub fn expose<'py>(py: Python<'py>, value: bool, data: Bound<'py, PyAny>) {{}}"""
    assert arguments(source, "fn expose") == ["py: Python<'py>", "value: bool", "data: Bound<'py, PyAny>"]
    if alias:
        assert arguments(source, "pyo3") == ['name = "public_name"']


def test_internal_bridge_prefix() -> None:
    source = """#[pyfunction]
pub(crate) fn _cursor_local<'py>(py: Python<'py>, owner: &Bound<'py, PyAny>, index: usize) {}"""
    assert arguments(source, "pub(crate) fn _cursor_local") == [
        "py: Python<'py>", "owner: &Bound<'py, PyAny>", "index: usize",
    ]


def test_packed_tuple() -> None:
    source = """#[pyo3(signature = (*args))]
fn new<'py>(args: &Bound<'py, PyTuple>) {}"""
    assert arguments(source, "signature =") == ["*args"]
    assert arguments(source, "fn new") == ["args: &Bound<'py, PyTuple>"]


def test_keyword_after_variadic_tuple() -> None:
    source = """#[pyo3(signature = (code, *codes, using=None))]
fn new<'py>(
    code: Bound<'py, PyAny>,
    codes: &Bound<'py, PyTuple>,
    using: Option<&Bound<'py, PyAny>>,
) {}"""
    assert arguments(source, "signature =") == ["code", "*codes", "using=None"]
    assert arguments(source, "fn new") == [
        "code: Bound<'py, PyAny>", "codes: &Bound<'py, PyTuple>", "using: Option<&Bound<'py, PyAny>>",
    ]


def test_macro_type_arguments_and_selective_definitions() -> None:
    source = """
macro_rules! skip { () => { hidden() } }
macro_rules! export { ($a:ty, $b:ty) => { visible() } }
export!(Result<Vec<(A, B)>, E>, Pair<X, Y>);
"""
    code = rust_mask(source, mask_macros=lambda name: name == "skip")
    assert_coordinates(source, code)
    assert "hidden" not in code
    assert "visible" in code
    spans = split_arguments(code, code.index("(", code.index("export!")), types=True)
    assert [source[start:end].strip() for start, end in spans] == ["Result<Vec<(A, B)>, E>", "Pair<X, Y>"]


@pytest.mark.parametrize("statement", [
    "if let Some(error) = self.error.take() { return Err(error); }",
    "if self.sent == 7 && fail() { return Err(error); }",
    "if let Some(peer) = peer { peer.close(); }",
    "if let Some((register, kwargs)) = &fork && !installed() { register(kwargs); }",
    "if x < 10 { hidden(); }",
    "if let Entry { value } = entry { hidden(value); }",
    "if ok() { a(); } else if let Some(v) = value { b(v); } else { c(); }",
    "while x != y && x >= 0 { x -= 1; }",
    "while let Some(v) = next() { consume(v); }",
    "for i in 0..len { use_it(i); }",
    "loop { break; }",
    "match x <= limit { true => a(), false => b() }",
])
def test_gated_control_flow_ends_before_next_statement(statement: str) -> None:
    prefix = "fn run() {\n"
    gated = "#[cfg(test)]\n" + statement
    suffix = "\n    live();\n}"
    source = prefix + gated + suffix
    code = rust_mask(source)
    assert_coordinates(source, code)
    assert code == prefix + re.sub(r"[^\n]", " ", gated) + suffix


@pytest.mark.parametrize("prefix", ["&", "&mut ", "&move ", "&mut move "])
def test_borrowed_closure_arguments(prefix: str) -> None:
    closure = prefix + "|visitor, payload| { visitor.write(payload) }"
    values = ["owner", "value", "sequences_first", closure]
    assert arguments("f(" + ", ".join(values) + ")", "f") == values
    assert arguments(f"f({prefix}|a,b| a+b, x)", "f") == [prefix + "|a,b| a+b", "x"]


@pytest.mark.parametrize("expression", [
    "len as usize + offset < limit", "len as usize + offset << 2",
    "len as usize * offset < limit", "len as usize & mask < limit",
    "x as Vec<Result<T, E>>", "x as *const Pair<A, B>",
    "x as <T as Trait<A, B>>::Output", "a || b", "a | b",
    "x as usize == a && b < c", "x as usize != a || b < c",
    "x as usize + a >> 2", "x as usize + a <= b", "x as usize + a >= b",
    "<<T as Trait<A, B>>::Item as Other<C, D>>::get()",
])
def test_cast_and_operator_boundaries(expression: str) -> None:
    assert arguments(f"record({expression}, offset > 0, offset)", "record") == [
        expression, "offset > 0", "offset",
    ]
    assert arguments(f"record({expression}, x)", "record") == [expression, "x"]


def test_cfg_trailing_comma() -> None:
    source = "#[cfg(test,)] fn hidden() {} #[cfg(any(test, unix),)] fn live() {}"
    assert rust_mask(source).strip() == "#[cfg(any(test, unix),)] fn live() {}"
    assert not rust_mask(source, exclude_cfg=lambda cfg: cfg == "any(test, unix),").strip()


def test_operators_in_parameter_types() -> None:
    params = ["pair: &&Pair<A, B>", "handler: impl Send + Handler<A, B>"]
    assert arguments("fn f(" + ", ".join(params) + ") {}", "fn f") == params


@pytest.mark.parametrize("api", ["connection_api", "$api"])
def test_injected_methods_keep_their_full_signature(api: str) -> None:
    source = f'''{api}!(Connection, {{
        #[cfg(test)] fn test_only(value: bool) {{}}
        #[pyo3(name = r#"convert"#, signature = (code, *codes, using=choose(1, 2)))]
        fn _convert(code: Bound<'_, PyAny>, /* nested /* ) */ */ codes: &Bound<'_, PyTuple>,
                    using: Option<&Bound<'_, PyAny>>) {{}}
    }}, $($options)*);'''
    code = rust_mask(source, keep_literals=True)
    assert_coordinates(source, code)
    assert "test_only" not in code
    assert matching_delimiter(code, code.index("{")) == source.index("}, $")
    assert arguments(source, "signature =") == ["code", "*codes", "using=choose(1, 2)"]
    spans = split_arguments(code, code.index("(", code.index("fn _convert")), types=True)
    assert [code[left:right].strip() for left, right in spans] == [
        "code: Bound<'_, PyAny>", "codes: &Bound<'_, PyTuple>", "using: Option<&Bound<'_, PyAny>>",
    ]


def test_stacked_method_attributes_preserve_the_next_impl() -> None:
    hidden = "#[pymethods] #[cfg(test)] impl Hidden { fn ignored() {} }"
    live = r'''#[pymethods]
        #[cfg_attr(unix, doc = r#"] ) }"#)]
        #[cfg(any(unix, /* nested /* ] */ */ windows))]
        impl Visible { #[new] fn _build(value: Bound<'_, PyAny>) {} }'''
    source = hidden + live
    code = rust_mask(source)
    assert_coordinates(source, code)
    assert not code[:len(hidden)].strip()
    assert code[len(hidden):] == rust_code(live)
    for attr in ("#[pymethods]", "#[cfg_attr", "#[cfg("):
        opening = code.index(attr) + 1
        closing = matching_delimiter(code, opening)
        assert source[closing:].splitlines()[0] == "]"
    assert arguments(source, "fn _build") == ["value: Bound<'_, PyAny>"]
