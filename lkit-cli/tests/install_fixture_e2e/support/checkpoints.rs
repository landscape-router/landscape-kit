use super::InstallHarness;
use std::time::{Duration, Instant};

// Includes hashing the debug binary, downloading it, compressing the protection
// backup and checking service health. Gate and crash recovery deadlines are separate.
pub(crate) const OPERATION_COMPLETION_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn operation_is_terminal(record: &serde_json::Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("succeeded" | "failed" | "cancelled" | "interrupted")
    )
}

pub(crate) fn print_operation_diagnostics(h: &InstallHarness) {
    // Read evidence directly: a stuck CLI must not block timeout diagnostics.
    // TestWorld exports bounded, redacted logs during panic cleanup.
    for directory in [h.run_dir().join("operations"), h.transactions_dir()] {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes)
            {
                eprintln!(
                    "{}: status={} stage={} phase={} exit_code={}",
                    path.display(),
                    record["status"],
                    record["stage"],
                    record["phase"],
                    record["exit_code"]
                );
            }
        }
    }
}

#[track_caller]
pub(crate) fn wait_for_checkpoint(h: &InstallHarness, name: &str, operation_kind: &str) {
    let deadline = Instant::now() + OPERATION_COMPLETION_TIMEOUT;
    loop {
        if h.run_dir()
            .join(format!("test-repair-{name}.reached"))
            .exists()
        {
            return;
        }
        // A completed workflow cannot reach its checkpoint. Inspect durable
        // results so neither a stuck CLI nor the longer budget hides failures.
        for entry in std::fs::read_dir(h.run_dir().join("operations"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json")
                && let Ok(bytes) = std::fs::read(&path)
                && let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && record["kind"] == operation_kind
                && operation_is_terminal(&record)
            {
                print_operation_diagnostics(h);
                panic!(
                    "{operation_kind} finished before checkpoint {name}: status={} stage={} exit_code={}",
                    record["status"], record["stage"], record["exit_code"]
                );
            }
        }
        if Instant::now() >= deadline {
            print_operation_diagnostics(h);
            panic!("timed out waiting for {operation_kind} checkpoint {name}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl InstallHarness {
    /// Observe two different scheduler passes, not just two reads of a stalled queue.
    #[track_caller]
    pub(crate) fn wait_for_blocked_request(&self, recovering: &str, kind: &str) -> String {
        let observe = || {
            wait_for_checkpoint(self, "recovery-blocked", kind);
            std::fs::remove_file(self.run_dir().join("test-repair-recovery-blocked.reached"))
                .unwrap();
            let output = self.command().args(["operation", "list"]).output().unwrap();
            super::assert_success(&output);
            let records: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(records.len(), 2);
            let active = records.iter().find(|r| r["id"] == recovering).unwrap();
            let queued = records.iter().find(|r| r["id"] != recovering).unwrap();
            assert_eq!(active["status"], "recovering");
            assert_eq!(queued["kind"], kind);
            assert_eq!(queued["status"], "queued");
            assert_eq!(queued["transaction_id"], serde_json::Value::Null);
            queued["id"].as_str().unwrap().to_owned()
        };
        let id = observe();
        assert_eq!(observe(), id, "the same request must stay queued");
        id
    }

    /// Only for already observed operations. The daemon atomically replaces
    /// each receipt, so polling it does not need a new CLI process per tick.
    #[track_caller]
    pub(crate) fn wait_for_status(
        &self,
        operation: &serde_json::Value,
        expected: &str,
        timeout: Duration,
    ) {
        let id = operation["id"].as_str().unwrap();
        let path = self
            .run_dir()
            .join("operations")
            .join(format!("{}.json", uuid::Uuid::parse_str(id).unwrap()));
        let start = Instant::now();
        loop {
            let bytes = std::fs::read(&path).unwrap();
            let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record["id"], id);
            if record["status"] == expected {
                return;
            }
            let terminal = operation_is_terminal(&record);
            if terminal || start.elapsed() >= timeout {
                print_operation_diagnostics(self);
                let reason = if terminal { "ended early" } else { "timed out" };
                panic!(
                    "operation {id} {reason} after {:?}: expected {expected}, status={} stage={}",
                    start.elapsed(),
                    record["status"],
                    record["stage"]
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
