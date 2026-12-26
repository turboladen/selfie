#![allow(dead_code, unused)]

#[path = "../../src/terminal_text.rs"]
mod terminal_text;
#[path = "../compile_support/tables.rs"]
mod tables;
#[path = "../../src/sentence.rs"]
mod sentence;

use selfie::package::{
    event::{OperationFailure, OperationSuccess},
    port::PackageError,
};
use sentence::Sentence;
use static_assertions::{assert_impl_all, assert_not_impl_any};
use terminal_text::{Literal, Shown, Trusted};

// Each line fails to build once the type implements the trait. A refused call
// would show the same thing, but rustc then prints a list of the types that do
// implement it, and which ones it lists changes with the toolchain and with
// every new impl.

// Text held in a string was never escaped, and a leaked `&'static str` is text
// like any other. The CLI's printers and cells take `impl Into<Shown>`, and
// tests/source_rules.rs holds every printer to that bound.
assert_not_impl_any!(String: Trusted, Into<Shown>);
assert_not_impl_any!(str: Trusted);
assert_not_impl_any!(&'static str: Trusted, Into<Shown>);

// A name held in a string is not a library sentence. A success summary is built
// from parts, so composed() shows it, which escapes each name in it as a name.
assert_not_impl_any!(String: Sentence);
assert_not_impl_any!(str: Sentence);
assert_not_impl_any!(&'static str: Sentence);
assert_not_impl_any!(OperationSuccess: Sentence);

// An operation's success or failure is an arm that words itself, so text, which
// may name a value, is not converted into one.
assert_not_impl_any!(String: Into<OperationSuccess>, Into<OperationFailure>);
assert_not_impl_any!(&'static str: Into<OperationSuccess>, Into<OperationFailure>);

// The same traits do hold for the types meant to have them.
assert_impl_all!(Literal: Trusted, Into<Shown>);
assert_impl_all!(std::io::Error: Sentence);
assert_impl_all!(PackageError: Into<OperationFailure>);

fn main() {}
