use super::model::{CheckResult, Status};

/// lkit 全局常驻 daemon 的运行状态检查。
///
/// root 会话的安装与生命周期操作依赖 daemon；非 root 检查报告警告。
pub fn run() -> Vec<CheckResult> {
    let root = unsafe { libc::geteuid() } == 0;
    let running = crate::daemon::is_running();
    let process = lkit_daemon(root, running);
    #[cfg(target_os = "linux")]
    if root && running {
        use crate::daemon_client::readiness;
        return vec![process, control(readiness::check(readiness::TIMEOUT))];
    }
    vec![process]
}

#[cfg(target_os = "linux")]
fn control(outcome: Result<(), crate::daemon_client::readiness::Problem>) -> CheckResult {
    let result = CheckResult::new("service.lkit_control", "daemon.sock");
    match outcome {
        Ok(()) => result.set(Status::Pass, "HTTP v1", crate::tr!("check.control_ready")),
        Err(issue) => result
            .set(
                Status::Error,
                issue.label(),
                crate::tr!("check.control_failed"),
            )
            .suggestion(issue.hint()),
    }
}

fn lkit_daemon(root: bool, running: bool) -> CheckResult {
    let result = CheckResult::new("service.lkit_daemon", "lkit daemon");
    match (root, running) {
        (false, _) => result.set(
            Status::Warning,
            crate::tr!("check.control_unverified"),
            crate::tr!(crate::keys::CHECK_LKIT_DAEMON_NON_ROOT_NOTE),
        ),
        (true, true) => result.set(
            Status::Pass,
            crate::tr!(crate::keys::CHECK_LKIT_DAEMON_RUNNING),
            crate::tr!(crate::keys::CHECK_LKIT_DAEMON_RUNNING_REASON),
        ),
        (true, false) => result
            .set(
                Status::Error,
                crate::tr!(crate::keys::CHECK_LKIT_DAEMON_NOT_RUNNING),
                crate::tr!(crate::keys::CHECK_LKIT_DAEMON_BLOCKS_DELEGATION),
            )
            .suggestion(crate::tr!(crate::keys::CHECK_LKIT_DAEMON_DEPLOY_HINT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::model::Status;

    #[test]
    fn only_root_can_verify_the_daemon() {
        assert_eq!(lkit_daemon(true, true).status, Status::Pass);
        assert_eq!(lkit_daemon(false, true).status, Status::Warning);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn control_failures_block_without_offering_deployment() {
        use crate::daemon_client::readiness::Problem;
        assert_eq!(control(Ok(())).status, Status::Pass);
        for issue in [Problem::Incompatible, Problem::Unavailable] {
            let failed = control(Err(issue));
            assert_eq!(failed.status, Status::Error);
            assert_eq!(failed.id, "service.lkit_control");
            assert!(failed.suggestion.contains("lkit self restart"));
        }
    }

    #[test]
    fn root_without_daemon_is_an_error_with_deploy_suggestion() {
        let result = lkit_daemon(true, false);
        assert_eq!(result.status, Status::Error);
        assert!(result.suggestion.contains("lkit self install"));
    }

    #[test]
    fn non_root_without_daemon_is_only_a_warning() {
        assert_eq!(lkit_daemon(false, false).status, Status::Warning);
    }
}
