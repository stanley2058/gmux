use std::collections::BTreeSet;
use std::path::Path;

const MATRIX: &str = include_str!("fixtures/terminal_feature_matrix.tsv");

#[test]
fn terminal_feature_matrix_covers_required_features() {
    let mut lines = MATRIX.lines();
    assert_eq!(
        lines.next(),
        Some("feature\tautomated_check\tmanual_local\tmanual_remote\tnotes")
    );

    let rows = lines
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let columns: Vec<_> = line.split('\t').collect();
            assert_eq!(columns.len(), 5, "invalid matrix row: {line}");
            for column in &columns {
                assert!(!column.trim().is_empty(), "empty matrix field: {line}");
            }
            columns[0]
        })
        .collect::<BTreeSet<_>>();

    let required = BTreeSet::from([
        "osc52_clipboard",
        "osc8_hyperlinks",
        "kitty_keyboard",
        "kitty_graphics",
        "bracketed_paste",
        "mouse_mode",
        "focus_events",
        "cursor_shape",
        "synchronized_output",
        "wide_graphemes",
        "notifications",
        "bell",
        "progress",
        "host_colors",
        "cursor_color",
        "color_depth",
        "terminal_identity",
        "shell_integration",
    ]);

    assert_eq!(rows, required);
}

#[test]
fn automated_checks_select_existing_tests() {
    let mut tests = Vec::new();
    collect_tests(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        "",
        &mut tests,
    );
    for row in MATRIX.lines().skip(1) {
        let check = row.split('\t').nth(1).unwrap();
        let filter = check.strip_prefix("cargo test --locked ").unwrap();
        assert!(
            tests.iter().any(|test| test.contains(filter)),
            "no test matches `{check}`"
        );
    }
}

/// Adds `module::test` for every test under `directory`.
fn collect_tests(directory: &Path, module: &str, tests: &mut Vec<String>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        let module = format!("{module}{name}::");
        if path.is_dir() {
            collect_tests(&path, &module, tests);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            let mut lines = source.lines().map(str::trim);
            while let Some(line) = lines.next() {
                if matches!(line, "#[test]" | "#[tokio::test]") {
                    let function = lines.find_map(|line| line.split_once("fn "));
                    let name = function.and_then(|(_, rest)| rest.split('(').next());
                    tests.push(format!("{module}{}", name.unwrap_or_default()));
                }
            }
        }
    }
}
