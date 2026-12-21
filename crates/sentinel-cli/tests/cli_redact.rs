use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;

fn temp_file(suffix: &str) -> std::path::PathBuf {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "sentinel-redact-{}-{id}-{suffix}.json",
        std::process::id()
    ))
}

#[test]
fn redacts_secrets_and_preserves_ttl_risk_metadata_with_stable_hmac() {
    let input = temp_file("input");
    let output = temp_file("output");
    let source = r#"{"contract_id":"CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM","entries":[{"identifier":"persistent:PrivateBalance","key_xdr_base64":"c2VjcmV0LWtleS14ZHI=","entry_xdr_base64":"c2VjcmV0LXZhbHVl","durability":"persistent","remaining_ledgers":123,"status":"critical"}] }"#;
    fs::write(&input, source).unwrap();
    let status = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args([
            "redact",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--salt",
            "local-test-secret",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let output_bytes = fs::read(&output).unwrap();
    let output_text = String::from_utf8(output_bytes.clone()).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output_bytes).unwrap();
    assert!(!output_text.contains("PrivateBalance"));
    assert!(!output_text.contains("c2VjcmV0"));
    assert_eq!(report["contract_id"], "CAAA...D2KM");
    assert_eq!(report["entries"][0]["durability"], "persistent");
    assert_eq!(report["entries"][0]["remaining_ledgers"], 123);
    assert_eq!(report["entries"][0]["status"], "critical");
    assert!(report["entries"][0]["key_xdr_base64"]
        .as_str()
        .unwrap()
        .starts_with("***:"));
    let second_output = temp_file("second-output");
    let second = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args([
            "redact",
            "--input",
            input.to_str().unwrap(),
            "--output",
            second_output.to_str().unwrap(),
            "--salt",
            "local-test-secret",
        ])
        .status()
        .unwrap();
    assert!(second.success());
    assert_eq!(
        fs::read(&output).unwrap(),
        fs::read(&second_output).unwrap()
    );
    fs::remove_file(input).unwrap();
    fs::remove_file(output).unwrap();
    fs::remove_file(second_output).unwrap();
}

#[test]
fn redacts_without_salt_and_emits_parseable_json_to_stdout() {
    let input = temp_file("input");
    fs::write(&input, r#"{"key":"private","remaining_ledgers":7}"#).unwrap();
    let output = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args(["redact", "--input", input.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["key"], "***");
    assert_eq!(value["remaining_ledgers"], 7);
    fs::remove_file(input).unwrap();
}

#[test]
fn redacts_directory_of_json_files_and_prints_deterministic_summary() {
    let temp = TempDir::new().unwrap();
    let input_dir = temp.path().join("incoming");
    let output_dir = temp.path().join("redacted");
    let second_output_dir = temp.path().join("redacted-again");
    fs::create_dir_all(input_dir.join("nested")).unwrap();
    fs::write(
        input_dir.join("b-report.json"),
        r#"{"contract_id":"CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM","entries":[{"identifier":"persistent:SecretB","key_xdr_base64":"c2VjcmV0LWI=","status":"ok"}]}"#,
    )
    .unwrap();
    fs::write(
        input_dir.join("a-report.json"),
        r#"{"contract_id":"CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM","entries":[{"key":"private-a","remaining_ledgers":5}]}"#,
    )
    .unwrap();
    fs::write(input_dir.join("notes.txt"), "not json").unwrap();

    let run = |out: &std::path::Path| {
        Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
            .args([
                "redact",
                "--input-dir",
                input_dir.to_str().unwrap(),
                "--output-dir",
                out.to_str().unwrap(),
                "--salt",
                "local-test-secret",
            ])
            .output()
            .unwrap()
    };

    let first = run(&output_dir);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = run(&second_output_dir);
    assert!(second.status.success());

    let summary = String::from_utf8(first.stdout).unwrap();
    assert_eq!(summary, String::from_utf8(second.stdout).unwrap());
    assert_eq!(
        summary,
        "Processed: a-report.json\nProcessed: b-report.json\nSkipped: nested\nSkipped: notes.txt\nSummary: processed=2 skipped=2\n"
    );

    for name in ["a-report.json", "b-report.json"] {
        let bytes = fs::read(output_dir.join(name)).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(!text.contains("private-a"));
        assert!(!text.contains("SecretB"));
        assert!(!text.contains("c2VjcmV0"));
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["contract_id"], "CAAA...D2KM");
    }
    assert!(!output_dir.join("notes.txt").exists());
    assert!(!output_dir.join("nested").exists());
    assert_eq!(
        fs::read(output_dir.join("a-report.json")).unwrap(),
        fs::read(second_output_dir.join("a-report.json")).unwrap()
    );
}

#[test]
fn rejects_same_input_and_output_directory_without_in_place() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("reports");
    fs::create_dir_all(&dir).unwrap();
    let source = r#"{"contract_id":"CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM","key":"private"}"#;
    fs::write(dir.join("report.json"), source).unwrap();

    let output = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args([
            "redact",
            "--input-dir",
            dir.to_str().unwrap(),
            "--output-dir",
            dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--in-place"), "{stderr}");
    assert_eq!(fs::read_to_string(dir.join("report.json")).unwrap(), source);
}

#[test]
fn allows_same_directory_with_in_place() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("reports");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("report.json"),
        r#"{"contract_id":"CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM","key":"private"}"#,
    )
    .unwrap();

    let output = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args([
            "redact",
            "--input-dir",
            dir.to_str().unwrap(),
            "--output-dir",
            dir.to_str().unwrap(),
            "--in-place",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = fs::read_to_string(dir.join("report.json")).unwrap();
    assert!(!text.contains("private"));
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["contract_id"], "CAAA...D2KM");
    assert_eq!(value["key"], "***");
}

#[test]
fn fails_cleanly_on_malformed_json_in_directory() {
    let temp = TempDir::new().unwrap();
    let input_dir = temp.path().join("incoming");
    let output_dir = temp.path().join("redacted");
    fs::create_dir_all(&input_dir).unwrap();
    fs::write(input_dir.join("broken.json"), "{not valid json").unwrap();
    fs::write(input_dir.join("good.json"), r#"{"key":"private"}"#).unwrap();

    let output = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args([
            "redact",
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            output_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("broken.json"), "{stderr}");
    assert!(stderr.contains("not valid JSON"), "{stderr}");
    assert!(!output_dir.exists());
}

#[test]
fn input_dir_requires_output_dir_or_in_place() {
    let temp = TempDir::new().unwrap();
    let input_dir = temp.path().join("incoming");
    fs::create_dir_all(&input_dir).unwrap();

    let output = Command::new(assert_cmd::cargo::cargo_bin("sentinel"))
        .args(["redact", "--input-dir", input_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--output-dir"), "{stderr}");
}
