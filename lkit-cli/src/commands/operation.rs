#[cfg(target_os = "linux")]
use crate::daemon_client::operation_snapshot;
use crate::daemon_operations::{self as operations, Record, Stage, Status};
use crate::deployment::plan::InstallError;
use clap::{Args, Subcommand};
use std::process::ExitCode;

#[derive(Debug, Args)]
pub struct OperationCommand {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, Subcommand)]
enum Action {
    Status {
        #[arg(value_parser = parse_operation_id)]
        id: String,
    },
    List,
    Cancel {
        #[arg(value_parser = parse_operation_id)]
        id: String,
    },
}

fn parse_operation_id(value: &str) -> Result<String, String> {
    operations::validate_id(value).map_err(|_| crate::tr!("tasks.invalid_id"))?;
    Ok(value.to_owned())
}

#[derive(serde::Deserialize)]
struct DownloadSnapshot {
    operation_id: String,
    #[cfg(target_os = "linux")]
    kind: String,
    revision: u64,
    status: Status,
    stage: Stage,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
}

#[cfg(not(target_os = "linux"))]
async fn operation_snapshot(_: &str) -> Option<DownloadSnapshot> {
    None
}

async fn refresh_download(
    records: &mut [Record],
    snapshot: impl AsyncFnOnce(&str) -> Option<DownloadSnapshot>,
) {
    // The daemon runs one download at a time. Never poll the history in list.
    let Some(record) = records
        .iter_mut()
        .find(|r| r.status == Status::Running && r.stage == Stage::Downloading)
    else {
        return;
    };
    let live = snapshot(&record.id).await;
    // A cancellation, stage transition or terminal result may have been
    // committed while the socket request was in flight.
    let Ok(latest) = operations::read(&record.id) else {
        return;
    };
    *record = latest;
    let Some(live) = live else {
        return;
    };
    #[cfg(target_os = "linux")]
    if live.kind != record.public_kind() {
        return;
    }
    if live.operation_id == record.id
        && live.revision == record.revision
        && live.status == Status::Running
        && live.stage == Stage::Downloading
        && record.status == live.status
        && record.stage == live.stage
    {
        record.downloaded_bytes = live.downloaded_bytes;
        record.total_bytes = live.total_bytes;
    }
}

fn debug_status(record: &Record) {
    eprintln!("{}", operations::timeline::debug_snapshot(record));
    match operations::timeline::read_events(&record.id) {
        Ok(entries) => {
            for entry in entries {
                eprintln!("[debug] {}", entry.display());
            }
        }
        Err(_) => eprintln!("[debug] operation timeline unavailable"),
    }
}

async fn query(
    action: &Action,
    snapshot: impl AsyncFnOnce(&str) -> Option<DownloadSnapshot>,
) -> Result<String, InstallError> {
    match action {
        Action::Status { id } => {
            let mut record = operations::read(id)?;
            refresh_download(std::slice::from_mut(&mut record), snapshot).await;
            if crate::cli::debug_enabled() {
                debug_status(&record);
            }
            serde_json::to_string_pretty(&record)
        }
        Action::List => {
            let mut records = operations::list()?;
            refresh_download(&mut records, snapshot).await;
            serde_json::to_string_pretty(&records)
        }
        Action::Cancel { id } => {
            serde_json::to_string_pretty(&operations::request_cancel(id).await?)
        }
    }
    .map_err(InstallError::StateWrite)
}

pub async fn run(args: &OperationCommand) -> ExitCode {
    match query(&args.action, operation_snapshot).await {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("lkit operation: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn downloading(root: &std::path::Path) -> Record {
        let record = operations::claim_for_test(root.display().to_string());
        operations::set_stage(&record.id, Stage::Downloading).unwrap();
        operations::read(&record.id).unwrap()
    }

    fn snapshot(record: &Record) -> Value {
        json!({
            "operation_id": record.id,
            "kind": record.public_kind(),
            "revision": record.revision,
            "status": "running",
            "stage": "downloading",
            "downloaded_bytes": 42,
            "total_bytes": 100,
            "message": "ignore public fields outside progress",
        })
    }

    #[tokio::test]
    async fn missing_record_and_offline_cancellation_remain_runtime_failures() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let id = uuid::Uuid::now_v7().to_string();
        for action in [Action::Status { id: id.clone() }, Action::Cancel { id }] {
            assert_eq!(run(&OperationCommand { action }).await, ExitCode::FAILURE);
        }
    }

    #[tokio::test]
    async fn malformed_transaction_id_in_history_is_not_a_cli_error() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let _reader = crate::daemon::test_queue_reader();
        let mut record = operations::submit(work.0.display().to_string()).unwrap();
        record.transaction_id = Some("invalid".into());
        let path = operations::directory().join(format!("{}.json", record.id));
        std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();

        let action = Action::Status { id: record.id };
        assert_eq!(run(&OperationCommand { action }).await, ExitCode::FAILURE);
    }

    #[tokio::test]
    async fn status_and_list_overlay_only_download_bytes_without_writing_the_record() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let _reader = crate::daemon::test_queue_reader();
        let record = downloading(&work.0);
        let queued = operations::submit(record.install_root.clone()).unwrap();
        let mut expected = record.clone();
        expected.downloaded_bytes = 42;
        expected.total_bytes = Some(100);
        let status = Action::Status {
            id: record.id.clone(),
        };
        for (action, online, offline) in [
            (status, json!(expected), json!(record)),
            (
                Action::List,
                json!([expected, queued]),
                json!([record, queued]),
            ),
        ] {
            let result = query(&action, async |id: &str| {
                assert_eq!(id, record.id);
                serde_json::from_value(snapshot(&record)).ok()
            })
            .await
            .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&result).unwrap(), online);

            // The socket is absent in this territory. No live bytes were written.
            let result = query(&action, operation_snapshot).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&result).unwrap(), offline);
        }
        operations::set_stage(&record.id, Stage::Preparing).unwrap();
    }

    #[tokio::test]
    async fn stale_snapshots_cannot_override_durable_progress_or_a_concurrent_transition() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let _reader = crate::daemon::test_queue_reader();
        let record = downloading(&work.0);
        let action = Action::Status {
            id: record.id.clone(),
        };
        for (key, value) in [
            ("operation_id", json!(uuid::Uuid::now_v7().to_string())),
            ("kind", json!("switch")),
            ("revision", json!(record.revision - 1)),
            ("revision", json!(record.revision + 1)),
            ("status", json!("cancelled")),
            ("stage", json!("preparing")),
            ("downloaded_bytes", Value::Null),
        ] {
            let mut reply = snapshot(&record);
            reply[key] = value;
            let result = query(&action, async |_: &str| serde_json::from_value(reply).ok())
                .await
                .unwrap();
            assert_eq!(result, serde_json::to_string_pretty(&record).unwrap());
        }
        let result = query(&action, async |id: &str| {
            operations::set_progress(id, 77, 0).unwrap();
            operations::set_stage(id, Stage::Preparing).unwrap();
            serde_json::from_value(snapshot(&record)).ok()
        })
        .await
        .unwrap();
        let prepared = operations::read(&record.id).unwrap();
        assert_eq!(
            (prepared.downloaded_bytes, prepared.total_bytes),
            (77, None)
        );
        assert_eq!(result, serde_json::to_string_pretty(&prepared).unwrap());
        let unchanged = query(&action, async |_: &str| panic!("no active download"))
            .await
            .unwrap();
        assert_eq!(unchanged, result);
    }
}
