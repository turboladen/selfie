// What `terminal_text.rs` and `sentence.rs` refuse at compile time: text that is
// not Trusted formatted by `shown!`, a placeholder other than `{}`, a foreign
// type marked Trusted, a `Literal` from anything but a literal, a kind built
// around unescaped text, a value that is not the library's passed to `sentence`,
// and a formatted String held as the library's generic success.
// Each case includes the modules by path, as selfie-cli has no library target.

#[test]
fn misuse_of_terminal_text_does_not_compile() {
    // `compile_pass/refused_types.rs` names the types that must not implement
    // the traits these cases turn on. The `.stderr` files hold rustc's wording,
    // so a toolchain update can change them; `TRYBUILD=overwrite` regenerates
    // them.
    let cases = trybuild::TestCases::new();
    cases.pass("tests/compile_pass/*.rs");
    cases.compile_fail("tests/compile_fail/*.rs");
}

// rustc picks which implementors to list, and its choice changes with the
// toolchain and with every new impl, so a snapshot holding the list would fail
// for a change that breaks nothing.
#[test]
fn no_snapshot_lists_the_types_that_implement_a_trait() {
    let snapshots: Vec<_> = std::fs::read_dir("tests/compile_fail")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "stderr"))
        .collect();
    assert!(!snapshots.is_empty(), "no snapshot was read");
    for path in snapshots {
        let text = std::fs::read_to_string(&path).unwrap();
        for list in ["types implement", "implements trait `"] {
            assert!(!text.contains(list), "{} pins a list", path.display());
        }
    }
}
