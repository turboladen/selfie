#![allow(dead_code, unused)]

#[path = "../../src/terminal_text.rs"]
mod terminal_text;
#[path = "../compile_support/tables.rs"]
mod tables;

// Trusted requires this seal, which terminal_text.rs asserts in its tests
// module, and no other module can name it, so none can mark text of its own as
// safe to print.
struct Raw(String);

impl terminal_text::sealed::TerminalTextSeal for Raw {}

fn main() {}
