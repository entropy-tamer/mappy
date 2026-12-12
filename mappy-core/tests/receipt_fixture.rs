//! Guards the checked-in project receipts.
//!
//! The admissibility checker reads these fields; a receipt that loses one is
//! refused, so the fixtures under `tests/receipts/` are checked here as well.
//! This is a shape check, not a re-run: the receipt names the commit that
//! produced it and is write-once.

use serde_json::Value;
use std::fs;
use std::path::Path;

const SCHEMA: &str = "project-receipt/v1";
const UNITS: [&str; 6] = [
    "case",
    "execution",
    "corpus-entry",
    "mutant",
    "test",
    "task",
];
const CLASSES: [&str; 7] = [
    "pass", "fail", "timeout", "oom", "error", "skipped", "not-run",
];
const CANARIES: [&str; 3] = ["pass", "fail", "absent"];

fn non_empty_string(value: &Value, field: &str) -> String {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("{field} must be a string"));
    assert!(!text.is_empty(), "{field} must not be empty");
    text.to_string()
}

#[test]
fn checked_in_receipts_keep_the_shared_schema_fields() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/receipts");
    let mut checked = 0;

    for entry in fs::read_dir(&dir).expect("tests/receipts exists") {
        let path = entry.expect("readable entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let name = path.display().to_string();
        let receipt: Value = serde_json::from_str(
            &fs::read_to_string(&path).unwrap_or_else(|err| panic!("{name}: {err}")),
        )
        .unwrap_or_else(|err| panic!("{name}: {err}"));

        assert_eq!(receipt["schema"], SCHEMA, "{name}: schema");
        assert_eq!(receipt["project"], "mappy", "{name}: project");
        non_empty_string(&receipt["repo"], "repo");
        non_empty_string(&receipt["receipt_id"], "receipt_id");

        let commit = non_empty_string(&receipt["commit"], "commit");
        assert!(
            (7..=40).contains(&commit.len()) && commit.chars().all(|c| c.is_ascii_hexdigit()),
            "{name}: commit {commit:?} is not a hex sha"
        );
        assert_eq!(receipt["dirty"], false, "{name}: dirty");
        let date = non_empty_string(&receipt["date"], "date");
        assert_eq!(date.len(), 10, "{name}: date {date:?}");
        assert_eq!(&date[4..5], "-", "{name}: date {date:?}");

        let command = receipt["command"].as_array().expect("command argv");
        assert!(!command.is_empty(), "{name}: empty command");
        assert!(
            command
                .iter()
                .all(|part| part.as_str().is_some_and(|text| !text.is_empty())),
            "{name}: command argv has an empty part"
        );
        non_empty_string(&receipt["cwd"], "cwd");
        let command_path = non_empty_string(&receipt["command_path"], "command_path");
        assert!(
            !command_path.starts_with('/')
                && !command_path.starts_with('~')
                && !command_path.contains("agent-tmp"),
            "{name}: command_path {command_path:?} is not a repo path"
        );
        assert_eq!(receipt["scratch"], false, "{name}: scratch");

        let arm = receipt["arm"].as_object().expect("arm object");
        for field in ["runner", "seed", "model", "quantization"] {
            non_empty_string(&arm[field], &format!("arm.{field}"));
        }
        assert_eq!(arm["model"], "none", "{name}: model");
        assert_eq!(arm["quantization"], "none", "{name}: quantization");

        let denominator = receipt["denominator"].as_object().expect("denominator");
        let unit = non_empty_string(&denominator["unit"], "denominator.unit");
        assert!(UNITS.contains(&unit.as_str()), "{name}: unit {unit:?}");
        let n = denominator["n"]
            .as_u64()
            .unwrap_or_else(|| panic!("{name}: denominator.n must be positive"));
        assert!(n > 0, "{name}: denominator.n is zero");
        non_empty_string(&denominator["counted"], "denominator.counted");
        if let Some(accepted) = denominator.get("accepted").and_then(Value::as_u64) {
            assert!(accepted <= n, "{name}: accepted {accepted} > n {n}");
        }

        let result = receipt["result"].as_object().expect("result object");
        let class = non_empty_string(&result["class"], "result.class");
        assert!(CLASSES.contains(&class.as_str()), "{name}: class {class:?}");
        non_empty_string(&result["oracle"], "result.oracle");
        let canary = non_empty_string(&result["canary"], "result.canary");
        assert!(
            CANARIES.contains(&canary.as_str()),
            "{name}: canary {canary:?}"
        );
        assert!(
            result["artifact_paths"].is_array(),
            "{name}: artifact_paths must be an array"
        );

        checked += 1;
    }

    assert!(checked >= 1, "no receipt fixtures under {dir:?}");
}
