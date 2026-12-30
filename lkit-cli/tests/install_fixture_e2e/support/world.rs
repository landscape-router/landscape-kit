use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use super::SYSTEMCTL_FIXTURE;

pub(crate) struct TestWorld {
    root: PathBuf,
    pub(crate) systemctl_config: PathBuf,
    pub(crate) init_config: PathBuf,
}

impl TestWorld {
    pub(crate) fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::var_os("LKIT_TEST_WORLD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        // Leave room for /territory/run/control/daemon.sock in Linux's sun_path.
        let root = base.join(format!("lkit-cli-fixture-{name:.8}-{unique:x}"));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir(&root).unwrap();
        Self::from_root(root)
    }

    fn from_root(root: PathBuf) -> Self {
        Self {
            systemctl_config: root.join("systemctl.json"),
            init_config: root.join("init.json"),
            root,
        }
    }

    /// Keep the same relative paths as an ordinary world so the diagnostic
    /// exporter can recognize receipts and timelines on the second filesystem.
    pub(crate) fn tmpfs_territory(&self) -> (PathBuf, Self) {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        assert!(super::e2e_enabled());
        let root = PathBuf::from("/dev/shm").join(format!("lkit-crossfs-{}", uuid::Uuid::now_v7()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let world = Self::from_root(root);
        assert_ne!(
            std::fs::metadata(&world.root).unwrap().dev(),
            std::fs::metadata(&self.root).unwrap().dev(),
            "cross-filesystem coverage requires distinct filesystem device IDs"
        );
        let territory = world.path("territory");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&territory)
            .unwrap();
        (territory, world)
    }

    pub(crate) fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
}

impl Drop for TestWorld {
    fn drop(&mut self) {
        // Preserve the failure state before teardown changes service markers.
        // Export errors must never replace the original test failure or skip cleanup.
        if std::thread::panicking()
            && let Some(directory) = std::env::var_os("LKIT_TEST_ARTIFACT_DIR")
        {
            let destination = PathBuf::from(directory).join(self.root.file_name().unwrap());
            if let Err(error) = lkit_test_fixture::diagnostics::export(&self.root, &destination) {
                eprintln!("fixture diagnostic export failed: {error:#}");
            } else {
                eprintln!("fixture failure snapshot: {}", destination.display());
            }
        }
        // 停掉 init 替身拉起的 daemon 进程(OpenRC/sysvinit 场景)。
        if self.init_config.is_file()
            && let Ok(content) = std::fs::read_to_string(&self.init_config)
            && let Ok(config) = serde_json::from_str::<serde_json::Value>(&content)
            && let Some(state_dir) = config["state_dir"].as_str()
        {
            let pid_path = PathBuf::from(state_dir).join("pids/lkit.pid");
            if let Ok(pid) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = pid.trim().parse::<i32>()
                && pid > 1
            {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        if self.systemctl_config.is_file() {
            for unit in ["landscape-router.service", "lkit.service"] {
                let _ = Command::new(SYSTEMCTL_FIXTURE)
                    .env(
                        lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
                        &self.systemctl_config,
                    )
                    .args(["stop", unit])
                    .output();
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
