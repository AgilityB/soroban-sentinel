use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{args::RedactArgs, commands::EXIT_INVALID_ARGS};

pub fn run_redact(args: RedactArgs) -> i32 {
    if let Some(input_dir) = args.input_dir.clone() {
        return run_directory_redact(&args, &input_dir);
    }
    run_single_redact(args)
}

fn run_single_redact(args: RedactArgs) -> i32 {
    let Some(input) = args.input.as_deref() else {
        eprintln!("Error: --input or --input-dir is required");
        return EXIT_INVALID_ARGS;
    };
    let output = match redact_file(input, args.salt.as_deref()) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("Error: {error}");
            return EXIT_INVALID_ARGS;
        }
    };
    if let Some(path) = args.output {
        if let Err(error) = write_output(&path, &output) {
            eprintln!("Error: cannot write output report: {error}");
            return EXIT_INVALID_ARGS;
        }
    } else if let Err(error) = io::stdout()
        .write_all(&output)
        .and_then(|_| io::stdout().write_all(b"\n"))
    {
        eprintln!("Error: cannot write redacted report: {error}");
        return EXIT_INVALID_ARGS;
    }
    0
}

fn redact_file(path: &Path, salt: Option<&str>) -> Result<Vec<u8>, String> {
    let source = fs::read(path).map_err(|error| format!("cannot read input report: {error}"))?;
    redact_bytes(&source, salt)
}

fn redact_bytes(source: &[u8], salt: Option<&str>) -> Result<Vec<u8>, String> {
    let mut report: Value = serde_json::from_slice(source)
        .map_err(|error| format!("input is not valid JSON: {error}"))?;
    redact_value(&mut report, salt);
    serde_json::to_vec_pretty(&report)
        .map_err(|error| format!("cannot serialize redacted report: {error}"))
}

fn run_directory_redact(args: &RedactArgs, input_dir: &Path) -> i32 {
    let input_dir = match fs::canonicalize(input_dir) {
        Ok(path) if path.is_dir() => path,
        Ok(_) => {
            eprintln!(
                "Error: --input-dir is not a directory: {}",
                input_dir.display()
            );
            return EXIT_INVALID_ARGS;
        }
        Err(error) => {
            eprintln!("Error: cannot read input directory: {error}");
            return EXIT_INVALID_ARGS;
        }
    };

    let output_dir = if args.in_place {
        if let Some(output_dir) = &args.output_dir {
            if !same_path(output_dir, &input_dir) {
                eprintln!("Error: --in-place cannot be combined with a different --output-dir");
                return EXIT_INVALID_ARGS;
            }
        }
        input_dir.clone()
    } else {
        let Some(output_dir) = &args.output_dir else {
            eprintln!("Error: --output-dir is required with --input-dir unless --in-place is set");
            return EXIT_INVALID_ARGS;
        };
        if same_path(output_dir, &input_dir) {
            eprintln!("Error: --output-dir must differ from --input-dir unless --in-place is set");
            return EXIT_INVALID_ARGS;
        }
        output_dir.clone()
    };

    let mut paths = match collect_top_level_entries(&input_dir) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("Error: cannot read input directory: {error}");
            return EXIT_INVALID_ARGS;
        }
    };
    paths.sort();

    let mut processed: Vec<(OsString, Vec<u8>)> = Vec::new();
    let mut skipped: Vec<OsString> = Vec::new();
    for path in paths {
        let Some(name) = path.file_name().map(|name| name.to_os_string()) else {
            continue;
        };
        if !is_top_level_json(&path) {
            skipped.push(name);
            continue;
        }
        let bytes = match redact_file(&path, args.salt.as_deref()) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("Error: cannot redact {}: {error}", name.to_string_lossy());
                return EXIT_INVALID_ARGS;
            }
        };
        processed.push((name, bytes));
    }

    if let Err(error) = fs::create_dir_all(&output_dir) {
        eprintln!("Error: cannot create output directory: {error}");
        return EXIT_INVALID_ARGS;
    }
    for (name, bytes) in &processed {
        if let Err(error) = write_output(&output_dir.join(name), bytes) {
            eprintln!(
                "Error: cannot write output report {}: {error}",
                name.to_string_lossy()
            );
            return EXIT_INVALID_ARGS;
        }
    }

    for (name, _) in &processed {
        println!("Processed: {}", name.to_string_lossy());
    }
    for name in &skipped {
        println!("Skipped: {}", name.to_string_lossy());
    }
    println!(
        "Summary: processed={} skipped={}",
        processed.len(),
        skipped.len()
    );
    0
}

fn collect_top_level_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
    }
    Ok(paths)
}

fn is_top_level_json(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (normalize_path(left), normalize_path(right)) {
        (Some(left), Some(right)) => left == right,
        _ => left == right,
    }
}

fn normalize_path(path: &Path) -> Option<PathBuf> {
    if let Ok(path) = fs::canonicalize(path) {
        return Some(path);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    fs::canonicalize(parent)
        .ok()
        .map(|parent| parent.join(name))
}

fn write_output(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

fn redact_value(value: &mut Value, salt: Option<&str>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                if key.eq_ignore_ascii_case("contract_id") {
                    if let Some(text) = child.as_str() {
                        *child = Value::String(mask_contract_id(text));
                    }
                } else if is_sensitive_key(key) {
                    let encoded = serde_json::to_vec(child).unwrap_or_default();
                    *child = Value::String(pseudonym(&encoded, salt));
                } else {
                    redact_value(child, salt);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item, salt);
            }
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "key" | "storage_key" | "key_summary" | "identifier" | "payload" | "value_xdr"
    ) || key.ends_with("_xdr")
        || key.ends_with("_xdr_base64")
        || key.ends_with("_payload")
}

fn mask_contract_id(value: &str) -> String {
    if value.chars().count() <= 8 {
        return "***".into();
    }
    let prefix: String = value.chars().take(4).collect();
    let suffix: String = value
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}...{suffix}")
}

fn pseudonym(value: &[u8], salt: Option<&str>) -> String {
    let Some(salt) = salt.filter(|salt| !salt.is_empty()) else {
        return "***".into();
    };
    // RFC 2104 HMAC-SHA-256 using SHA-256's 64-byte block size.
    let mut key = salt.as_bytes().to_vec();
    if key.len() > 64 {
        key = Sha256::digest(&key).to_vec();
    }
    key.resize(64, 0);
    let mut inner_pad = vec![0x36; 64];
    let mut outer_pad = vec![0x5c; 64];
    for (index, byte) in key.iter().enumerate() {
        inner_pad[index] ^= byte;
        outer_pad[index] ^= byte;
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(value);
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner.finalize());
    format!("***:{}", hex(&outer.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
