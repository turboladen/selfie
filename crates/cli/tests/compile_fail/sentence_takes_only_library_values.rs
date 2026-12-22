#![allow(dead_code, unused)]

#[path = "../../src/terminal_text.rs"]
mod terminal_text;
#[path = "../compile_support/tables.rs"]
mod tables;
#[path = "../../src/sentence.rs"]
mod sentence;

// sentence() asks for a Sentence, so being printable is not enough. The
// argument is generic because rustc lists the types that do implement Sentence
// when it refuses a concrete one. compile_pass/refused_types.rs holds the
// concrete types to not being a Sentence.
fn show<T: std::fmt::Display>(value: T) {
    let _ = sentence::sentence(value);
}

fn main() {}
