#![allow(dead_code, unused)]

#[path = "../../src/terminal_text.rs"]
mod terminal_text;
#[path = "../compile_support/tables.rs"]
mod tables;

use terminal_text::shown;

// shown! asks each argument to be Trusted, so being printable is not enough.
// The argument is generic because rustc lists the types that do implement
// Trusted when it refuses a concrete one. compile_pass/refused_types.rs holds
// the concrete types to not being Trusted.
fn show<T: std::fmt::Display>(text: T) {
    let _ = shown!("{}", text);
}

fn main() {}
