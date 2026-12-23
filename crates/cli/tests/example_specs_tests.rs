pub mod common;

use std::{collections::BTreeSet, fs, path::PathBuf};

use common::{CLEAN, run_sandboxed, setup_default_test_config, shown};

fn examples_directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples")
}

// A reader copies an example into a package directory and runs it, so each one
// has to validate with nothing to report. A warning counts too: `sync push`
// refuses a spec that draws one. Validation resolves dependencies in every
// environment a spec declares, and runs none of its commands.
#[test]
fn every_example_spec_validates_with_nothing_to_report() {
    let temp_dir = setup_default_test_config();
    let examples = examples_directory();
    let examples = examples.to_str().unwrap();

    let names: BTreeSet<String> = fs::read_dir(examples)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "yaml"))
        .map(|path| path.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    assert!(names.contains("ripgrep"), "no examples found: {names:?}");

    for name in &names {
        let out = run_sandboxed(
            &temp_dir,
            &["-e", "macos", "-p", examples, "spec", "validate", name],
        );
        assert_eq!(out.code, Some(CLEAN), "{name}: {}", shown(&out));
        assert!(
            shown(&out).contains(&format!("Package '{name}' validation completed")),
            "{name}: {}",
            shown(&out)
        );
    }
}
