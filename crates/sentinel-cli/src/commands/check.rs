//! One-shot, sequential fleet checks.

use std::num::{NonZeroU32, NonZeroU64};

use sentinel_core::adapters::SorobanRpcClient;
use sentinel_core::domain::durability_migration::RentRates;
use sentinel_core::domain::histogram::{ExpirationHistogram, HistogramBucket};
use sentinel_core::domain::{RiskLevel, StorageEntry};
use sentinel_core::error::SentinelError;
use sentinel_core::usecases::ScanContractUseCase;
use serde::Serialize;

use crate::args::CheckArgs;
use crate::commands::{
    EXIT_CRITICAL_OR_ARCHIVED, EXIT_INVALID_ARGS, EXIT_OK, EXIT_RPC_FAILURE, EXIT_WARN,
};
use crate::config::load_manifest;
use crate::formatters::{render_text_with_options, JsonTTLReport};

#[derive(Serialize)]
struct ContractResult {
    id: String,
    name: Option<String>,
    status: Option<RiskLevel>,
    report: Option<JsonTTLReport>,
    error: Option<String>,
}

#[derive(Default, Serialize)]
struct Summary {
    total: usize,
    ok: usize,
    warn: usize,
    critical: usize,
    archived: usize,
    failed: usize,
}

impl Summary {
    fn exit_code(&self) -> i32 {
        if self.failed > 0 {
            EXIT_RPC_FAILURE
        } else if self.critical + self.archived > 0 {
            EXIT_CRITICAL_OR_ARCHIVED
        } else if self.warn > 0 {
            EXIT_WARN
        } else {
            EXIT_OK
        }
    }
}

#[derive(Serialize)]
struct FleetReport {
    contracts: Vec<ContractResult>,
    summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiration_histogram: Option<Vec<HistogramBucket>>,
}

pub async fn run_check(args: CheckArgs) -> i32 {
    if let Some(id) = &args.contract_id {
        return run_monitoring_check(id, &args.scan).await;
    }
    let rpc_env = match std::env::var("SOROBAN_RPC_URL") {
        Ok(url) => Some(url),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            eprintln!("Error: SOROBAN_RPC_URL must be UTF-8");
            return EXIT_INVALID_ARGS;
        }
    };
    let fleet = match load_manifest(&args.config, rpc_env.as_deref()) {
        Ok(fleet) => fleet,
        Err(error) => {
            eprintln!("Error: {error}");
            return EXIT_INVALID_ARGS;
        }
    };
    let reader = match super::scan::build_rate_limited_reader(
        SorobanRpcClient::new(fleet.rpc_url),
        args.scan.rate_limit_rps.or(fleet.rate_limit_rps),
        args.scan.rate_limit_burst.or(fleet.rate_limit_burst),
    ) {
        Ok(r) => r,
        Err(error) => {
            eprintln!("Error: {error}");
            return EXIT_INVALID_ARGS;
        }
    };
    let scan = ScanContractUseCase::new(reader);
    let json = args.format == "json";
    let mut overall = FleetReport {
        contracts: Vec::with_capacity(fleet.contracts.len()),
        summary: Summary {
            total: fleet.contracts.len(),
            ..Summary::default()
        },
        expiration_histogram: None,
    };
    let mut histogram_entries: Vec<StorageEntry> = Vec::new();
    let mut histogram_latest_ledger: u32 = 0;
    let mut histogram_velocity: f64 = 5.0;
    for contract in fleet.contracts {
        let id = contract.request.contract_id_strkey.clone();
        if !json {
            if let Some(name) = &contract.name {
                println!("=== {name} ({id}) ===");
            } else {
                println!("=== {id} ===");
            }
        }
        let (status, report, error) = match scan.execute(contract.request).await {
            Ok(report) => {
                crate::telemetry::record_scan_metrics(&report);
                let status = report.overall_status;
                match status {
                    RiskLevel::Ok => overall.summary.ok += 1,
                    RiskLevel::Warn => overall.summary.warn += 1,
                    RiskLevel::Critical => overall.summary.critical += 1,
                    RiskLevel::Archived => overall.summary.archived += 1,
                }
                if args.histogram {
                    histogram_latest_ledger = histogram_latest_ledger.max(report.latest_ledger);
                    if report.ledger_velocity_seconds.is_finite()
                        && report.ledger_velocity_seconds > 0.0
                    {
                        histogram_velocity = report.ledger_velocity_seconds;
                    }
                    for entry in &report.entries {
                        histogram_entries.push(StorageEntry::new(
                            entry.key_identifier.clone(),
                            entry.entry_type,
                            entry.durability,
                            entry.byte_size,
                            entry.live_until_ledger,
                            report.latest_ledger,
                        ));
                    }
                }
                if !json {
                    println!("{}", render_text_with_options(&report, args.no_color));
                }
                (
                    Some(status),
                    json.then(|| JsonTTLReport::from(&report)),
                    None,
                )
            }
            Err(error) => {
                overall.summary.failed += 1;
                // RPC endpoints and response bodies can contain connection credentials.
                let error = match error {
                    SentinelError::RpcConnectionTimeout(_) => {
                        "RPC connection failed or timed out".to_owned()
                    }
                    SentinelError::RpcResponseError { code, .. } => {
                        format!("RPC request failed (code {code})")
                    }
                    SentinelError::SerializationError(_) => {
                        "RPC response could not be decoded".to_owned()
                    }
                    _ => "Contract scan failed".to_owned(),
                };
                if !json {
                    println!("Error: {error}");
                }
                (None, None, Some(error))
            }
        };
        if json {
            overall.contracts.push(ContractResult {
                id,
                name: contract.name,
                status,
                report,
                error,
            });
        }
    }
    if args.histogram {
        let rates = RentRates {
            fee_per_rent_kib_stroops: 0,
            persistent_denominator: NonZeroU64::new(1).expect("non-zero"),
            temporary_denominator: NonZeroU64::new(1).expect("non-zero"),
            ledgers_per_year: NonZeroU32::new(6_307_200).expect("non-zero"),
            code_rent_discount: NonZeroU32::new(1).expect("non-zero"),
        };
        if let Ok(hist) = ExpirationHistogram::aggregate(
            &histogram_entries,
            histogram_latest_ledger,
            histogram_velocity,
            &rates,
        ) {
            overall.expiration_histogram = Some(hist.buckets);
        }
    }
    if json {
        match serde_json::to_string_pretty(&overall) {
            Ok(output) => println!("{output}"),
            Err(error) => {
                eprintln!("Error: {error}");
                return EXIT_RPC_FAILURE;
            }
        }
    } else {
        let s = &overall.summary;
        println!(
            "Overall summary: {} contracts, {} OK, {} WARN, {} CRITICAL, {} ARCHIVED, {} FAILED",
            s.total, s.ok, s.warn, s.critical, s.archived, s.failed
        );
        if let Some(buckets) = &overall.expiration_histogram {
            println!("Expiration histogram:");
            for bucket in buckets {
                let bar = "#".repeat(bucket.count.min(40));
                println!(
                    "  {:<10} {:>4} ({} bytes) {bar}",
                    format!("{:?}", bucket.bucket),
                    bucket.count,
                    bucket.total_bytes
                );
            }
        }
    }
    overall.summary.exit_code()
}

async fn run_monitoring_check(id: &str, options: &crate::args::StorageScanOptions) -> i32 {
    let report = match super::top_consumers::scan_entries(id, options).await {
        Ok(report) => report,
        Err((_, error)) => {
            println!("SENTINEL UNKNOWN - {error}");
            return 3;
        }
    };
    let (code, status) = match report.overall_status {
        RiskLevel::Ok => (0, "OK"),
        RiskLevel::Warn => (1, "WARNING"),
        RiskLevel::Critical | RiskLevel::Archived => (2, "CRITICAL"),
    };
    let Some(remaining) = report
        .entries
        .iter()
        .map(|entry| entry.remaining_ledgers)
        .min()
    else {
        println!("SENTINEL UNKNOWN - no resolved storage entries");
        return 3;
    };
    let thresholds =
        super::resolve_threshold_config(options.warning_threshold, options.critical_threshold)
            .expect("scan_entries validated thresholds");
    println!(
        "SENTINEL {status} - contract {}: {} entries {} | remaining_ledgers={};{}:;{}:;0;",
        report.contract_id,
        report.entries.len(),
        if code == 0 {
            "healthy"
        } else {
            "require attention"
        },
        remaining.max(0),
        thresholds.warning_ledgers,
        thresholds.critical_ledgers
    );
    code
}
