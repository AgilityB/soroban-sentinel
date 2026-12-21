//! Execution logic for the `sentinel restore` command.
//!
//! Detects archived persistent/contract-instance keys, builds a CAP-0046
//! `RestoreFootprintOp`, simulates the resource fee, and emits an unsigned
//! transaction plus ready-to-run `stellar contract restore` commands. No
//! private keys are handled or used.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use sentinel_core::adapters::{
    derive_contract_instance_key, derive_persistent_key_from_scval, derive_persistent_symbol_key,
    derive_persistent_xdr_key, parse_contract_id, parse_key_expr, validate_rpc_url,
    SorobanRpcClient, MAX_RPC_RESPONSE_BYTES,
};
use sentinel_core::domain::plan_restore_footprint;
use sentinel_core::error::SentinelError;
use sentinel_core::ports::{LedgerReader, RawLedgerEntry};
use serde::{Deserialize, Serialize};
use stellar_strkey::ed25519::PublicKey as AccountStrkey;
use stellar_xdr::curr::{
    ExtensionPoint, LedgerFootprint, LedgerKey, Limits, Memo, MuxedAccount, Operation,
    OperationBody, Preconditions, ReadXdr, ScVal, SequenceNumber, SorobanResources,
    SorobanTransactionData, Transaction, TransactionEnvelope, TransactionExt,
    TransactionV1Envelope, Uint256, VecM, WriteXdr,
};

use crate::args::RestoreArgs;
use crate::commands::scan::{resolve_rpc_url, EXIT_INVALID_ARGS, EXIT_RPC_FAILURE};
use crate::formatters::{JsonEntryReport, JsonTTLReport};

#[derive(Debug)]
enum RestoreCommandError {
    Invalid(String),
    Rpc(String),
}

impl From<SentinelError> for RestoreCommandError {
    fn from(error: SentinelError) -> Self {
        match error {
            SentinelError::InvalidContractAddress(_)
            | SentinelError::InvalidXdrKey(_)
            | SentinelError::InvalidRpcUrl(_) => Self::Invalid(error.to_string()),
            _ => Self::Rpc(error.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
enum TargetKind {
    Instance,
    Symbol(String),
    ScVal(String),
}

#[derive(Debug, Clone)]
struct RestoreTarget {
    ledger_key_xdr: String,
    kind: TargetKind,
    archived: bool,
}

#[derive(Debug, Deserialize)]
struct RpcResponse<T> {
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SimulationResult {
    min_resource_fee: Option<FeeValue>,
    transaction_data: Option<String>,
    results: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FeeValue {
    String(String),
    Number(u64),
}

impl FeeValue {
    fn parse(self) -> Result<u64, String> {
        match self {
            Self::String(value) => value
                .parse::<u64>()
                .map_err(|error| format!("invalid minResourceFee '{}': {}", value, error)),
            Self::Number(value) => Ok(value),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RestoreOutput {
    contract_id: String,
    network: String,
    latest_ledger: u32,
    source_account: String,
    signed: bool,
    archived_keys: Vec<String>,
    resource_fee_stroops: u64,
    base_fee_stroops: u32,
    total_fee_stroops: u64,
    footprint_xdr_base64: String,
    transaction_xdr_base64: String,
    stellar_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RestoreReportOutput {
    from_report: String,
    source_account: String,
    signed: bool,
    total_archived_entries: usize,
    total_fee_stroops: u64,
    contracts: Vec<RestoreOutput>,
}

#[derive(Debug, Clone)]
struct ReportContractTargets {
    contract_id: String,
    network: Option<String>,
    targets: Vec<RestoreTarget>,
}

/// Executes the restore command and returns the CLI exit code.
pub async fn run_restore(args: RestoreArgs) -> i32 {
    match run_restore_inner(args).await {
        Ok(rendered) => {
            println!("{}", rendered);
            0
        }
        Err(RestoreCommandError::Invalid(message)) => {
            eprintln!("Error: {message}");
            EXIT_INVALID_ARGS
        }
        Err(RestoreCommandError::Rpc(message)) => {
            eprintln!("Error: {message}");
            EXIT_RPC_FAILURE
        }
    }
}

async fn run_restore_inner(args: RestoreArgs) -> Result<String, RestoreCommandError> {
    if args.submit {
        return Err(RestoreCommandError::Invalid(
            "--submit requires a signed transaction; `sentinel restore` only assembles unsigned restoration transactions. Sign the emitted XDR and submit it explicitly.".to_string(),
        ));
    }
    if args.base_fee == 0 {
        return Err(RestoreCommandError::Invalid(
            "--base-fee must be greater than 0".to_string(),
        ));
    }

    if let Some(report_path) = &args.from_report {
        return run_restore_from_report(&args, report_path).await;
    }

    let contract_id = args.contract_id.clone().ok_or_else(|| {
        RestoreCommandError::Invalid(
            "CONTRACT_ID is required unless --from-report is provided".to_string(),
        )
    })?;
    let output = restore_single_contract(&args, &contract_id, &args.network, None).await?;
    render_single_output(&args.format, &output)
}

async fn run_restore_from_report(
    args: &RestoreArgs,
    report_path: &Path,
) -> Result<String, RestoreCommandError> {
    let groups = load_archived_targets_from_report(report_path)?;
    if groups.is_empty() {
        let message = format!(
            "No archived entries found in report '{}'; nothing to restore.",
            report_path.display()
        );
        return render_noop_output(&args.format, report_path, &message);
    }

    let mut outputs = Vec::with_capacity(groups.len());
    let mut total_archived = 0usize;
    let mut total_fee = 0u64;
    for group in groups {
        let network = group
            .network
            .clone()
            .unwrap_or_else(|| args.network.clone());
        let output = restore_contract_targets(
            args,
            &group.contract_id,
            &network,
            group.targets,
            Some("report"),
        )
        .await?;
        total_archived += output.archived_keys.len();
        total_fee = total_fee
            .checked_add(output.total_fee_stroops)
            .ok_or_else(|| {
                RestoreCommandError::Invalid(
                    "total fee overflow across report contracts".to_string(),
                )
            })?;
        outputs.push(output);
    }

    let source_account = outputs
        .first()
        .map(|o| o.source_account.clone())
        .unwrap_or_else(|| "(none)".to_string());
    let report_output = RestoreReportOutput {
        from_report: report_path.display().to_string(),
        source_account,
        signed: false,
        total_archived_entries: total_archived,
        total_fee_stroops: total_fee,
        contracts: outputs,
    };

    if args.format == "json" {
        serde_json::to_string_pretty(&report_output).map_err(|error| {
            RestoreCommandError::Invalid(format!("failed to encode restore output: {error}"))
        })
    } else {
        Ok(render_report_text(&report_output))
    }
}

fn render_noop_output(
    format: &str,
    report_path: &Path,
    message: &str,
) -> Result<String, RestoreCommandError> {
    if format == "json" {
        let payload = serde_json::json!({
            "from_report": report_path.display().to_string(),
            "archived_entries": 0,
            "total_fee_stroops": 0,
            "contracts": [],
            "message": message,
        });
        serde_json::to_string_pretty(&payload).map_err(|error| {
            RestoreCommandError::Invalid(format!("failed to encode restore output: {error}"))
        })
    } else {
        Ok(message.to_string())
    }
}

fn render_single_output(
    format: &str,
    output: &RestoreOutput,
) -> Result<String, RestoreCommandError> {
    if format == "json" {
        serde_json::to_string_pretty(output).map_err(|error| {
            RestoreCommandError::Invalid(format!("failed to encode restore output: {error}"))
        })
    } else {
        Ok(render_text(output))
    }
}

async fn restore_single_contract(
    args: &RestoreArgs,
    contract_id: &str,
    network: &str,
    preselected_targets: Option<Vec<RestoreTarget>>,
) -> Result<RestoreOutput, RestoreCommandError> {
    let contract_id_bytes = parse_contract_id(contract_id)?;
    let mut targets = match preselected_targets {
        Some(targets) => targets,
        None => derive_targets(args, &contract_id_bytes)?,
    };
    let mut seen = HashSet::with_capacity(targets.len());
    targets.retain(|target| seen.insert(target.ledger_key_xdr.clone()));
    restore_contract_targets(args, contract_id, network, targets, None).await
}

async fn restore_contract_targets(
    args: &RestoreArgs,
    contract_id: &str,
    network: &str,
    mut targets: Vec<RestoreTarget>,
    source_hint: Option<&str>,
) -> Result<RestoreOutput, RestoreCommandError> {
    let contract_id_bytes = parse_contract_id(contract_id)?;
    if targets.is_empty() {
        // Preserve existing behavior: no explicit keys means restore instance.
        targets = derive_targets(args, &contract_id_bytes)?;
    }
    let mut seen = HashSet::with_capacity(targets.len());
    targets.retain(|target| seen.insert(target.ledger_key_xdr.clone()));

    let rpc_url =
        resolve_rpc_url(network, args.rpc_url.as_deref()).map_err(RestoreCommandError::Invalid)?;
    validate_rpc_url(&rpc_url)?;

    let source_key = match args.source_account.as_deref() {
        Some(account) => AccountStrkey::from_string(account).map_err(|error| {
            RestoreCommandError::Invalid(format!("Invalid source account '{}': {}", account, error))
        })?,
        None => AccountStrkey(contract_id_bytes),
    };
    let source_account = args
        .source_account
        .clone()
        .unwrap_or_else(|| source_key.to_string());

    let client = SorobanRpcClient::new(&rpc_url);
    let latest = client.get_latest_ledger().await?;
    let requested_keys: Vec<String> = targets
        .iter()
        .map(|target| target.ledger_key_xdr.clone())
        .collect();
    let entries = client.get_ledger_entries(&requested_keys).await?;
    let found: HashMap<&str, &RawLedgerEntry> = entries
        .iter()
        .map(|entry| (entry.key_xdr_base64.as_str(), entry))
        .collect();

    for target in &mut targets {
        target.archived = match found.get(target.ledger_key_xdr.as_str()) {
            None => true,
            Some(entry) => entry.live_until_ledger_seq <= latest.sequence,
        };
    }

    let archived_targets: Vec<&RestoreTarget> =
        targets.iter().filter(|target| target.archived).collect();
    if archived_targets.is_empty() {
        let msg = if source_hint == Some("report") {
            format!(
                "No archived keys found for contract {} in report; nothing to restore",
                contract_id
            )
        } else {
            "No archived keys found for the requested targets; nothing to restore".to_string()
        };
        return Err(RestoreCommandError::Invalid(msg));
    }

    let ledger_keys = archived_targets
        .iter()
        .map(|target| decode_ledger_key(&target.ledger_key_xdr))
        .collect::<Result<Vec<_>, _>>()?;
    let plan = plan_restore_footprint(&ledger_keys)
        .map_err(|error| RestoreCommandError::Invalid(error.to_string()))?;
    let footprint_xdr = plan
        .to_xdr_base64()
        .map_err(|error| RestoreCommandError::Invalid(error.to_string()))?;

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| {
            RestoreCommandError::Rpc(format!("failed to create RPC client: {error}"))
        })?;

    let sequence = i64::from(latest.sequence);
    let initial_data = soroban_data(&plan.footprint, 0);
    let initial_envelope = build_envelope(source_key.0, sequence, args.base_fee, initial_data)?;
    let simulation = simulate_transaction(&http_client, &rpc_url, &initial_envelope).await?;

    if let Some(results) = &simulation.results {
        for result in results {
            if let Some(error) = result.get("error").and_then(|value| value.as_str()) {
                return Err(RestoreCommandError::Rpc(format!(
                    "simulateTransaction reported an operation error: {error}"
                )));
            }
        }
    }

    let resource_fee = simulation
        .min_resource_fee
        .ok_or_else(|| {
            RestoreCommandError::Rpc(
                "simulateTransaction response is missing minResourceFee".to_string(),
            )
        })?
        .parse()
        .map_err(RestoreCommandError::Rpc)?;
    let total_fee = resource_fee
        .checked_add(u64::from(args.base_fee))
        .ok_or_else(|| {
            RestoreCommandError::Invalid("simulated transaction fee overflow".to_string())
        })?;
    let transaction_fee = u32::try_from(total_fee).map_err(|_| {
        RestoreCommandError::Invalid(format!(
            "simulated transaction fee {} exceeds the XDR u32 fee limit",
            total_fee
        ))
    })?;

    let transaction_data = match simulation.transaction_data {
        Some(data_xdr) => {
            let data = SorobanTransactionData::from_xdr_base64(&data_xdr, Limits::none()).map_err(
                |error| {
                    RestoreCommandError::Rpc(format!(
                        "simulateTransaction returned invalid transactionData XDR: {error}"
                    ))
                },
            )?;
            if data.resources.footprint != plan.footprint {
                return Err(RestoreCommandError::Rpc(
                    "simulateTransaction changed the requested restore footprint".to_string(),
                ));
            }
            data
        }
        None => soroban_data(&plan.footprint, 0),
    };
    let final_data = SorobanTransactionData {
        resource_fee: i64::try_from(resource_fee).map_err(|_| {
            RestoreCommandError::Invalid("resource fee exceeds the XDR i64 limit".to_string())
        })?,
        ..transaction_data
    };
    let final_envelope = build_envelope(source_key.0, sequence, transaction_fee, final_data)?;
    let transaction_xdr = final_envelope
        .to_xdr_base64(Limits::none())
        .map_err(|error| {
            RestoreCommandError::Invalid(format!("failed to encode transaction XDR: {error}"))
        })?;

    let stellar_commands = archived_targets
        .iter()
        .map(|target| {
            stellar_restore_command(contract_id, target, network, args.source_account.as_deref())
        })
        .collect();

    Ok(RestoreOutput {
        contract_id: contract_id.to_string(),
        network: network.to_string(),
        latest_ledger: latest.sequence,
        source_account,
        signed: false,
        archived_keys: archived_targets
            .iter()
            .map(|target| target.ledger_key_xdr.clone())
            .collect(),
        resource_fee_stroops: resource_fee,
        base_fee_stroops: args.base_fee,
        total_fee_stroops: total_fee,
        footprint_xdr_base64: footprint_xdr,
        transaction_xdr_base64: transaction_xdr,
        stellar_commands,
    })
}

fn derive_targets(
    args: &RestoreArgs,
    contract_id: &[u8; 32],
) -> Result<Vec<RestoreTarget>, RestoreCommandError> {
    let mut targets = Vec::new();

    for symbol in &args.key {
        targets.push(RestoreTarget {
            ledger_key_xdr: derive_persistent_symbol_key(contract_id, symbol)?,
            kind: TargetKind::Symbol(symbol.clone()),
            archived: false,
        });
    }

    for scval_xdr in &args.key_xdr {
        targets.push(RestoreTarget {
            ledger_key_xdr: derive_persistent_xdr_key(contract_id, scval_xdr)?,
            kind: TargetKind::ScVal(scval_xdr.clone()),
            archived: false,
        });
    }

    for expression in &args.key_expr {
        let scval: ScVal = parse_key_expr(expression)?;
        let scval_xdr = scval
            .to_xdr_base64(Limits::none())
            .map_err(|error| RestoreCommandError::Invalid(error.to_string()))?;
        targets.push(RestoreTarget {
            ledger_key_xdr: derive_persistent_key_from_scval(contract_id, scval)?,
            kind: TargetKind::ScVal(scval_xdr),
            archived: false,
        });
    }

    if targets.is_empty() {
        targets.push(RestoreTarget {
            ledger_key_xdr: derive_contract_instance_key(contract_id)?,
            kind: TargetKind::Instance,
            archived: false,
        });
    }

    Ok(targets)
}

fn load_archived_targets_from_report(
    path: &Path,
) -> Result<Vec<ReportContractTargets>, RestoreCommandError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        RestoreCommandError::Invalid(format!(
            "failed to read report '{}': {error}",
            path.display()
        ))
    })?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        RestoreCommandError::Invalid(format!("invalid JSON report '{}': {error}", path.display()))
    })?;

    let mut reports: Vec<JsonTTLReport> = Vec::new();
    if let Some(contracts) = value.get("contracts").and_then(|v| v.as_array()) {
        // Fleet/check JSON report shape.
        for item in contracts {
            if let Some(report_value) = item.get("report") {
                if report_value.is_null() {
                    continue;
                }
                let report: JsonTTLReport =
                    serde_json::from_value(report_value.clone()).map_err(|error| {
                        RestoreCommandError::Invalid(format!(
                            "invalid embedded report in '{}': {error}",
                            path.display()
                        ))
                    })?;
                reports.push(report);
            }
        }
        if reports.is_empty() && value.get("contracts").is_some() {
            return Ok(Vec::new());
        }
    }

    if reports.is_empty() {
        // Single scan/check report shape.
        if value.get("contract_id").is_some() && value.get("entries").is_some() {
            let report: JsonTTLReport = serde_json::from_value(value).map_err(|error| {
                RestoreCommandError::Invalid(format!(
                    "invalid TTL report '{}': {error}",
                    path.display()
                ))
            })?;
            reports.push(report);
        } else {
            return Err(RestoreCommandError::Invalid(format!(
                "unsupported report format in '{}': expected a JSON TTL report or check --format json report",
                path.display()
            )));
        }
    }

    let mut grouped: Vec<ReportContractTargets> = Vec::new();
    for report in reports {
        let contract_id = report.contract_id.clone();
        let contract_id_bytes = parse_contract_id(&contract_id)?;
        let mut targets = Vec::new();
        for entry in &report.entries {
            if !entry.status.eq_ignore_ascii_case("archived") {
                continue;
            }
            if let Some(target) = target_from_report_entry(&contract_id_bytes, entry)? {
                targets.push(target);
            }
        }
        if targets.is_empty() {
            continue;
        }
        // Dedup keys per contract.
        let mut seen = HashSet::new();
        targets.retain(|t| seen.insert(t.ledger_key_xdr.clone()));
        grouped.push(ReportContractTargets {
            contract_id,
            network: Some(report.network.clone()),
            targets,
        });
    }

    Ok(grouped)
}

fn target_from_report_entry(
    contract_id: &[u8; 32],
    entry: &JsonEntryReport,
) -> Result<Option<RestoreTarget>, RestoreCommandError> {
    let id = entry.identifier.as_str();
    if id == "instance" {
        return Ok(Some(RestoreTarget {
            ledger_key_xdr: derive_contract_instance_key(contract_id)?,
            kind: TargetKind::Instance,
            archived: true,
        }));
    }
    if let Some(xdr) = id.strip_prefix("persistent_xdr:") {
        return Ok(Some(RestoreTarget {
            ledger_key_xdr: derive_persistent_xdr_key(contract_id, xdr)?,
            kind: TargetKind::ScVal(xdr.to_string()),
            archived: true,
        }));
    }
    if let Some(rest) = id.strip_prefix("persistent:") {
        // Symbol identifiers are stored as persistent:<symbol>. Key expressions
        // are stored as persistent:<expr>. Prefer symbol when valid.
        let is_symbol = !rest.is_empty()
            && rest.len() <= 32
            && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if is_symbol {
            return Ok(Some(RestoreTarget {
                ledger_key_xdr: derive_persistent_symbol_key(contract_id, rest)?,
                kind: TargetKind::Symbol(rest.to_string()),
                archived: true,
            }));
        }
        // Try parsing as key expression.
        let scval = parse_key_expr(rest)?;
        let scval_xdr = scval
            .to_xdr_base64(Limits::none())
            .map_err(|error| RestoreCommandError::Invalid(error.to_string()))?;
        return Ok(Some(RestoreTarget {
            ledger_key_xdr: derive_persistent_key_from_scval(contract_id, scval)?,
            kind: TargetKind::ScVal(scval_xdr),
            archived: true,
        }));
    }
    // code_wasm or unknown entry kinds are not restorable via restore footprint.
    Ok(None)
}

fn decode_ledger_key(key_xdr: &str) -> Result<LedgerKey, RestoreCommandError> {
    LedgerKey::from_xdr_base64(key_xdr, Limits::none())
        .map_err(|error| RestoreCommandError::Invalid(format!("invalid LedgerKey XDR: {error}")))
}

fn soroban_data(footprint: &LedgerFootprint, resource_fee: i64) -> SorobanTransactionData {
    SorobanTransactionData {
        ext: ExtensionPoint::V0,
        resources: SorobanResources {
            footprint: footprint.clone(),
            instructions: 0,
            read_bytes: 0,
            write_bytes: 0,
        },
        resource_fee,
    }
}

fn build_envelope(
    source_account: [u8; 32],
    sequence: i64,
    fee: u32,
    transaction_data: SorobanTransactionData,
) -> Result<TransactionEnvelope, RestoreCommandError> {
    let operation = Operation {
        source_account: None,
        body: OperationBody::RestoreFootprint(stellar_xdr::curr::RestoreFootprintOp {
            ext: ExtensionPoint::V0,
        }),
    };
    let operations = VecM::<Operation, 100>::try_from(vec![operation]).map_err(|error| {
        RestoreCommandError::Invalid(format!("failed to build restore operation: {error}"))
    })?;
    let transaction = Transaction {
        source_account: MuxedAccount::Ed25519(Uint256(source_account)),
        fee,
        seq_num: SequenceNumber(sequence),
        cond: Preconditions::None,
        memo: Memo::None,
        operations,
        ext: TransactionExt::V1(transaction_data),
    };
    Ok(TransactionEnvelope::Tx(TransactionV1Envelope {
        tx: transaction,
        signatures: VecM::default(),
    }))
}

async fn simulate_transaction(
    client: &reqwest::Client,
    rpc_url: &str,
    envelope: &TransactionEnvelope,
) -> Result<SimulationResult, RestoreCommandError> {
    let transaction_xdr = envelope
        .to_xdr_base64(Limits::none())
        .map_err(|error| RestoreCommandError::Invalid(error.to_string()))?;
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "simulateTransaction",
        "params": { "transaction": transaction_xdr }
    });
    let response = client
        .post(rpc_url)
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            RestoreCommandError::Rpc(format!("simulateTransaction request failed: {error}"))
        })?;
    let status = response.status();
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        RestoreCommandError::Rpc(format!("failed to read simulation response: {error}"))
    })? {
        if body.len().saturating_add(chunk.len()) > MAX_RPC_RESPONSE_BYTES {
            return Err(RestoreCommandError::Rpc(format!(
                "simulateTransaction response exceeded the {} byte limit",
                MAX_RPC_RESPONSE_BYTES
            )));
        }
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(RestoreCommandError::Rpc(format!(
            "simulateTransaction returned HTTP {}: {}",
            status,
            String::from_utf8_lossy(&body)
        )));
    }
    let response: RpcResponse<SimulationResult> =
        serde_json::from_slice(&body).map_err(|error| {
            RestoreCommandError::Rpc(format!(
                "invalid simulateTransaction JSON response: {error}"
            ))
        })?;
    if let Some(error) = response.error {
        return Err(RestoreCommandError::Rpc(format!(
            "simulateTransaction RPC error {}: {}",
            error.code, error.message
        )));
    }
    response.result.ok_or_else(|| {
        RestoreCommandError::Rpc("simulateTransaction response is missing result".to_string())
    })
}

fn stellar_restore_command(
    contract_id: &str,
    target: &RestoreTarget,
    network: &str,
    source_account: Option<&str>,
) -> String {
    let mut parts = vec![
        "stellar".to_string(),
        "contract".to_string(),
        "restore".to_string(),
        "--id".to_string(),
        contract_id.to_string(),
    ];
    match &target.kind {
        TargetKind::Instance => {}
        TargetKind::Symbol(symbol) => {
            parts.push("--key".to_string());
            parts.push(symbol.clone());
            parts.push("--durability".to_string());
            parts.push("persistent".to_string());
        }
        TargetKind::ScVal(scval_xdr) => {
            parts.push("--key-xdr".to_string());
            parts.push(scval_xdr.clone());
            parts.push("--durability".to_string());
            parts.push("persistent".to_string());
        }
    }
    parts.push("--network".to_string());
    parts.push(network.to_string());
    if let Some(source) = source_account {
        parts.push("--source-account".to_string());
        parts.push(source.to_string());
    }
    parts.push("--build-only".to_string());
    parts.join(" ")
}

fn render_text(output: &RestoreOutput) -> String {
    let mut text = String::new();
    text.push_str("State Restoration Plan\n");
    text.push_str("======================\n");
    text.push_str(&format!("Contract:        {}\n", output.contract_id));
    text.push_str(&format!("Network:         {}\n", output.network));
    text.push_str(&format!("Latest ledger:   {}\n", output.latest_ledger));
    text.push_str(&format!("Source account:  {}\n", output.source_account));
    text.push_str(&format!(
        "Archived keys:   {}\n",
        output.archived_keys.len()
    ));
    text.push_str(&format!(
        "Resource fee:    {} stroops\n",
        output.resource_fee_stroops
    ));
    text.push_str(&format!(
        "Base fee:        {} stroops\n",
        output.base_fee_stroops
    ));
    text.push_str(&format!(
        "Total fee:       {} stroops\n",
        output.total_fee_stroops
    ));
    text.push_str("Signed:          false\n\n");
    text.push_str("Archived ledger key XDRs:\n");
    for key in &output.archived_keys {
        text.push_str(&format!("  {}\n", key));
    }
    text.push_str("\nFootprint XDR (base64):\n");
    text.push_str(&format!("{}\n\n", output.footprint_xdr_base64));
    text.push_str("Unsigned transaction XDR (base64):\n");
    text.push_str(&format!("{}\n\n", output.transaction_xdr_base64));
    text.push_str("Ready-to-run Stellar CLI commands (add your own signing step):\n");
    for command in &output.stellar_commands {
        text.push_str(&format!("  {}\n", command));
    }
    text
}

fn render_report_text(output: &RestoreReportOutput) -> String {
    let mut text = String::new();
    text.push_str("Batch State Restoration Plan\n");
    text.push_str("============================\n");
    text.push_str(&format!("Report:          {}\n", output.from_report));
    text.push_str(&format!("Source account:  {}\n", output.source_account));
    text.push_str(&format!(
        "Archived entries: {}\n",
        output.total_archived_entries
    ));
    text.push_str(&format!(
        "Total fee:       {} stroops\n",
        output.total_fee_stroops
    ));
    text.push_str("Signed:          false\n");
    for (idx, contract) in output.contracts.iter().enumerate() {
        text.push_str(&format!(
            "\n[{}] Contract {} ({})\n",
            idx + 1,
            contract.contract_id,
            contract.network
        ));
        text.push_str(&format!(
            "  Archived keys: {}\n",
            contract.archived_keys.len()
        ));
        text.push_str(&format!(
            "  Resource fee:  {} stroops\n",
            contract.resource_fee_stroops
        ));
        text.push_str(&format!(
            "  Base fee:      {} stroops\n",
            contract.base_fee_stroops
        ));
        text.push_str(&format!(
            "  Total fee:     {} stroops\n",
            contract.total_fee_stroops
        ));
        text.push_str("  Unsigned transaction XDR (base64):\n");
        text.push_str(&format!("  {}\n", contract.transaction_xdr_base64));
    }
    text
}
