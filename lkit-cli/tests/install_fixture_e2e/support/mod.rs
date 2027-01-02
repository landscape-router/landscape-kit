use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;

mod checkpoints;
mod harness;
mod ports;
mod pty;
mod repo;
mod transactions;
pub(crate) mod world;

pub(crate) use self::checkpoints::{
    OPERATION_COMPLETION_TIMEOUT, operation_is_terminal, print_operation_diagnostics,
    wait_for_checkpoint,
};
pub(crate) use self::harness::{InstallHarness, write_valid_state_at};
pub(crate) use self::ports::TestPorts;
pub(crate) use self::pty::{Confirmation, Pty, attach_pty};
pub(crate) use self::repo::{
    RepositoryServer, SelfUpgradeFixture, frontend_files_for, repository_files,
    repository_files_for, sha256, static_zip_for,
};
pub(crate) use self::transactions::{
    read_only_transaction, transaction_count, transaction_of_operation,
};
pub(crate) use self::world::TestWorld;

/// e2e fixture 套件守卫:仅在显式设置 `LKIT_E2E=1` 时执行。该套件会部署真实 systemd
/// 服务并生成真实进程,本地误跑(如被 `daemon::` 这类子串过滤器匹配)会在宿主机
/// 上挂起并泄漏进程;缺少环境变量时所有测试直接跳过。
pub(crate) fn e2e_enabled() -> bool {
    std::env::var_os("LKIT_E2E").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(crate) fn require_fixture_root() {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "this scenario must run in the isolated root fixture job"
    );
}

pub(crate) const VERSION: &str = "1.2.3";
pub(crate) const LKIT: &str = env!("CARGO_BIN_EXE_lkit");
pub(crate) const LANDSCAPE_FIXTURE: &str = env!("CARGO_BIN_EXE_lkit-landscape-fixture");
const SYSTEMCTL_FIXTURE: &str = env!("CARGO_BIN_EXE_lkit-test-systemctl");
pub(crate) static E2E_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn systemctl(world: &TestWorld, args: &[&str]) -> Output {
    Command::new(SYSTEMCTL_FIXTURE)
        .env(
            lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
            &world.systemctl_config,
        )
        .args(args)
        .output()
        .unwrap()
}

pub(crate) fn write_json(path: &Path, value: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

/// Callers retain a process guard so a timeout kills and reaps the CLI.
#[track_caller]
pub(crate) fn wait_for_cli(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + OPERATION_COMPLETION_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "CLI {} did not exit",
            child.id()
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub(crate) fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn assert_invalid_transaction_ids(
    h: &InstallHarness,
    command: &str,
    action: &str,
    current_id: &str,
) {
    let compact = current_id.replace('-', "");
    for (lang, id, message) in [
        ("en", "test-id", "Invalid operation or transaction ID."),
        ("zh", compact.as_str(), "无效"),
    ] {
        let out = h
            .command()
            .args(["--lang", lang, command, action, "--transaction", id])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--transaction") && stderr.contains(id) && stderr.contains(message),
            "{out:?}"
        );
    }
}

pub(crate) fn assert_host_services_masked(harness: &InstallHarness, units: &[&str]) {
    for unit in units {
        let state = harness.host.join("systemd-state/units").join(unit);
        assert!(state.join("masked").is_file(), "{unit} was not masked");
        assert!(!state.join("active").exists(), "{unit} remains active");
        assert!(
            state.join("enabled").exists(),
            "{unit} lost its captured startup choice"
        );
        assert!(
            harness.host.join("units").join(unit).is_file()
                || state.join("vendor-definition").is_file()
        );
    }
}

pub(crate) fn assert_host_services_restored(harness: &InstallHarness, units: &[&str]) {
    for unit in units {
        let state = harness.host.join("systemd-state/units").join(unit);
        assert!(state.join("active").is_file(), "{unit} was not restarted");
        assert!(state.join("enabled").is_file(), "{unit} was not re-enabled");
        assert!(!state.join("masked").exists(), "{unit} remains masked");
        assert!(
            harness.host.join("units").join(unit).is_file()
                || state.join("vendor-definition").is_file()
        );
    }
}
