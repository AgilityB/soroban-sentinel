use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};

use sentinel_core::adapters::parse_contract_id;
use sentinel_core::adapters::{
    derive_contract_code_key, derive_contract_instance_key, extract_wasm_hash_from_instance_entry,
    safe_xdr_limits, SorobanRpcClient,
};
use sentinel_core::ports::reader::LedgerReader;
use sentinel_core::usecases::discover_storage_keys;
use stellar_xdr::curr::{LedgerEntry, LedgerEntryData, LedgerKey, ReadXdr, ScVal};

use crate::args::InitArgs;
use crate::commands::{resolve_rpc_url, resolve_threshold_config, EXIT_INVALID_ARGS, EXIT_OK};

fn prompt(label: &str) -> Result<String, String> {
    print!("{label}: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut value = String::new();
    io::stdin()
        .read_line(&mut value)
        .map_err(|e| e.to_string())?;
    let value = value.trim().to_owned();
    if value.is_empty() {
        Err(format!("{label} must not be empty"))
    } else {
        Ok(value)
    }
}

pub async fn run_init(mut args: InitArgs) -> i32 {
    if args.output.exists() && !args.force {
        eprintln!(
            "Error: output '{}' already exists; pass --force to replace it",
            args.output.display()
        );
        return EXIT_INVALID_ARGS;
    }
    if !args.non_interactive && args.contracts.is_empty() {
        match prompt("Contract ID") {
            Ok(id) => args.contracts.push(id),
            Err(error) => {
                eprintln!("Error: {error}");
                return EXIT_INVALID_ARGS;
            }
        }
    }
    if args.contracts.is_empty() {
        eprintln!("Error: provide at least one --contract in non-interactive mode");
        return EXIT_INVALID_ARGS;
    }
    let rpc_url = match resolve_rpc_url(&args.network, args.rpc_url.as_deref()) {
        Ok(url) => url,
        Err(error) => {
            eprintln!("Error: {error}");
            return EXIT_INVALID_ARGS;
        }
    };
    if let Err(error) = resolve_threshold_config(args.warning_threshold, args.critical_threshold) {
        eprintln!("Error: {error}");
        return EXIT_INVALID_ARGS;
    }
    for id in &args.contracts {
        if let Err(error) = parse_contract_id(id) {
            eprintln!("Error: invalid contract ID '{id}': {error}");
            return EXIT_INVALID_ARGS;
        }
    }
    let critical = args.critical_threshold.unwrap_or_else(|| {
        resolve_threshold_config(args.warning_threshold, None)
            .unwrap()
            .critical_ledgers
    });
    let discovered = if args.discover {
        discover_contract_keys(&rpc_url, &args.contracts).await
    } else {
        None
    };
    let mut manifest = format!(
        "[defaults]\nnetwork = {}\nwarning_threshold = {}\ncritical_threshold = {}\n\n",
        toml_string(&args.network),
        args.warning_threshold,
        critical
    );
    for id in &args.contracts {
        manifest.push_str("[[contracts]]\n");
        manifest.push_str(&format!("id = {}\n", toml_string(id)));
        let keys = if args.discover {
            let mut combined = args.keys.iter().cloned().collect::<BTreeSet<_>>();
            if let Some(discovered_keys) = discovered.as_ref().and_then(|map| map.get(id)) {
                combined.extend(discovered_keys.iter().cloned());
            }
            combined.into_iter().collect::<Vec<_>>()
        } else {
            args.keys.clone()
        };
        if !keys.is_empty() {
            let keys = keys
                .iter()
                .map(|key| toml_string(key))
                .collect::<Vec<_>>()
                .join(", ");
            manifest.push_str(&format!("keys = [{keys}]\n"));
        } else if args.discover {
            manifest.push_str("keys = []\n");
        }
        manifest.push('\n');
    }
    if let Some(parent) = args.output.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            eprintln!(
                "Error: output directory '{}' does not exist",
                parent.display()
            );
            return EXIT_INVALID_ARGS;
        }
    }
    let result = if args.force {
        fs::write(&args.output, manifest)
    } else {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&args.output)
            .and_then(|mut file| file.write_all(manifest.as_bytes()))
    };
    match result {
        Ok(()) => {
            println!("Wrote manifest to {}", args.output.display());
            EXIT_OK
        }
        Err(error) => {
            eprintln!(
                "Error: could not write '{}': {error}",
                args.output.display()
            );
            EXIT_INVALID_ARGS
        }
    }
}

async fn discover_contract_keys(
    rpc_url: &str,
    contracts: &[String],
) -> Option<std::collections::BTreeMap<String, Vec<String>>> {
    let client = SorobanRpcClient::new(rpc_url);
    let mut discovered = std::collections::BTreeMap::new();
    for contract_id in contracts {
        let keys = discover_one_contract(&client, contract_id)
            .await
            .unwrap_or_default();
        if keys.is_empty() {
            eprintln!(
                "Note: no discoverable void storage keys found for contract {contract_id}; writing keys = []"
            );
        }
        discovered.insert(contract_id.clone(), keys);
    }
    Some(discovered)
}

async fn discover_one_contract(
    client: &SorobanRpcClient,
    contract_id: &str,
) -> Result<Vec<String>, String> {
    let contract_bytes = parse_contract_id(contract_id).map_err(|error| error.to_string())?;
    let instance_key =
        derive_contract_instance_key(&contract_bytes).map_err(|error| error.to_string())?;
    let entries = client
        .get_ledger_entries(std::slice::from_ref(&instance_key))
        .await
        .map_err(|error| error.to_string())?;
    let instance = entries
        .iter()
        .find(|entry| entry.key_xdr_base64 == instance_key)
        .ok_or_else(|| "contract instance entry not found".to_string())?;
    let wasm_hash = extract_wasm_hash_from_instance_entry(&instance.entry_xdr_base64)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "contract executable is not WASM".to_string())?;
    let code_key = derive_contract_code_key(&wasm_hash).map_err(|error| error.to_string())?;
    let code_entries = client
        .get_ledger_entries(std::slice::from_ref(&code_key))
        .await
        .map_err(|error| error.to_string())?;
    let code = code_entries
        .iter()
        .find(|entry| entry.key_xdr_base64 == code_key)
        .ok_or_else(|| "contract code entry not found".to_string())?;
    let ledger_entry = LedgerEntry::from_xdr_base64(&code.entry_xdr_base64, safe_xdr_limits())
        .map_err(|error| error.to_string())?;
    let LedgerEntryData::ContractCode(contract_code) = ledger_entry.data else {
        return Ok(Vec::new());
    };
    let candidates =
        discover_storage_keys(contract_id, &contract_code).map_err(|error| error.to_string())?;
    let mut names = BTreeSet::new();
    for key in candidates {
        if let LedgerKey::ContractData(data) = key {
            if let Some(name) = ledger_key_symbol_name(&data.key) {
                names.insert(name);
            }
        }
    }
    Ok(names.into_iter().collect())
}

fn ledger_key_symbol_name(key: &ScVal) -> Option<String> {
    match key {
        ScVal::Symbol(symbol) => std::str::from_utf8(symbol.as_slice())
            .ok()
            .map(str::to_owned),
        ScVal::Vec(Some(values)) => values.first().and_then(ledger_key_symbol_name),
        _ => None,
    }
}

fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}
