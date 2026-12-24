use super::*;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("lkit-openrc-check-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("init.d")).unwrap();
        std::fs::create_dir_all(root.join("runlevels/default")).unwrap();
        Self(root)
    }
    fn service(&self, name: &str) {
        std::fs::write(self.0.join("init.d").join(name), "fixture").unwrap();
    }
    fn info(&self, names: &[&str], query: impl Fn(&str) -> Option<i32>) -> Option<UnitInfo> {
        openrc_info_at(
            &self.0.join("init.d"),
            &self.0.join("runlevels"),
            names,
            query,
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn missing_openrc_services_are_not_unknown_and_do_not_query_systemctl() {
    let fixture = Fixture::new();
    let info = fixture
        .info(
            &[
                "networkmanager",
                "NetworkManager",
                "systemd-resolved",
                "firewalld",
            ],
            |_| panic!("absent service must not be queried"),
        )
        .unwrap();
    assert_eq!(
        info,
        UnitInfo {
            installed: false,
            active: false,
            enabled: false
        }
    );
}

#[test]
fn openrc_aliases_and_runlevels_are_checked_without_real_service_processes() {
    let fixture = Fixture::new();
    fixture.service("NetworkManager");
    std::os::unix::fs::symlink(
        fixture.0.join("init.d/NetworkManager"),
        fixture.0.join("runlevels/default/NetworkManager"),
    )
    .unwrap();
    let info = fixture
        .info(&["networkmanager", "NetworkManager"], |name| {
            assert_eq!(name, "NetworkManager");
            Some(0)
        })
        .unwrap();
    assert_eq!(
        info,
        UnitInfo {
            installed: true,
            active: true,
            enabled: true
        }
    );
}

#[test]
fn stopped_openrc_services_are_distinct_from_query_failures() {
    let fixture = Fixture::new();
    fixture.service("firewalld");
    assert_eq!(
        fixture.info(&["firewalld"], |_| Some(3)).unwrap(),
        UnitInfo {
            installed: true,
            active: false,
            enabled: false
        }
    );
    assert!(fixture.info(&["firewalld"], |_| None).is_none());
    assert!(fixture.info(&["firewalld"], |_| Some(32)).is_none());
}

#[test]
fn selinux_empty_mount_point_and_unreadable_interface_are_distinct() {
    let dir = std::env::temp_dir().join(format!("lkit-selinux-check-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("enforce");
    assert_eq!(
        super::selinux_at(&path).status,
        crate::check::model::Status::Pass
    );
    std::fs::write(&path, "1").unwrap();
    assert_eq!(
        super::selinux_at(&path).status,
        crate::check::model::Status::Warning
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(
        super::selinux_at(&path).status,
        crate::check::model::Status::Unknown
    );
    std::fs::remove_dir_all(dir).unwrap();
}

struct SysvFixture(std::path::PathBuf);
impl SysvFixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("lkit-sysvinit-check-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("init.d")).unwrap();
        std::fs::create_dir_all(root.join("rc2.d")).unwrap();
        std::fs::create_dir_all(root.join("rcS.d")).unwrap();
        Self(root)
    }
    fn service(&self, name: &str) {
        std::fs::write(self.0.join("init.d").join(name), "#!/bin/sh\n").unwrap();
    }
    fn info(&self, names: &[&str], query: impl Fn(&str) -> Option<i32>) -> Option<UnitInfo> {
        sysvinit_info_at(&self.0.join("init.d"), &self.0, names, query)
    }
}
impl Drop for SysvFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn missing_sysvinit_services_are_not_unknown_and_do_not_query_status() {
    let fixture = SysvFixture::new();
    let info = fixture
        .info(
            &[
                "network-manager",
                "NetworkManager",
                "networkmanager",
                "systemd-resolved",
                "firewalld",
            ],
            |_| panic!("absent sysvinit service must not be queried"),
        )
        .unwrap();
    assert_eq!(
        info,
        UnitInfo {
            installed: false,
            active: false,
            enabled: false,
        }
    );
}

#[test]
fn sysvinit_aliases_and_rc_d_start_links_are_checked_without_real_processes() {
    let fixture = SysvFixture::new();
    fixture.service("network-manager");
    // Stop link (K) alone means disabled.
    std::os::unix::fs::symlink(
        "../init.d/network-manager",
        fixture.0.join("rc2.d/K01network-manager"),
    )
    .unwrap();
    // Unrelated directory in rc_root must be ignored.
    std::fs::create_dir_all(fixture.0.join("other.d")).unwrap();
    std::os::unix::fs::symlink(
        "../init.d/network-manager",
        fixture.0.join("other.d/S02network-manager"),
    )
    .unwrap();
    let disabled = fixture
        .info(
            &["network-manager", "NetworkManager", "networkmanager"],
            |name| {
                assert_eq!(name, "network-manager");
                Some(3)
            },
        )
        .unwrap();
    assert_eq!(
        disabled,
        UnitInfo {
            installed: true,
            active: false,
            enabled: false,
        }
    );

    // Start link (S[0-9][0-9]<script>) in rc[0-6S].d marks enabled.
    std::os::unix::fs::symlink(
        "../init.d/network-manager",
        fixture.0.join("rc2.d/S02network-manager"),
    )
    .unwrap();
    let enabled_active = fixture
        .info(
            &["network-manager", "NetworkManager", "networkmanager"],
            |name| {
                assert_eq!(name, "network-manager");
                Some(0)
            },
        )
        .unwrap();
    assert_eq!(
        enabled_active,
        UnitInfo {
            installed: true,
            active: true,
            enabled: true,
        }
    );
}

#[test]
fn sysvinit_lsb_exit_codes_distinguish_stopped_from_unknown_failures() {
    let fixture = SysvFixture::new();
    fixture.service("firewalld");
    for stopped_code in [1, 2, 3] {
        assert_eq!(
            fixture
                .info(&["firewalld"], |_| Some(stopped_code))
                .unwrap(),
            UnitInfo {
                installed: true,
                active: false,
                enabled: false,
            },
            "LSB status code {stopped_code} should mean stopped"
        );
    }
    for unknown_code in [Some(4), Some(5), Some(127), None] {
        assert!(
            fixture.info(&["firewalld"], |_| unknown_code).is_none(),
            "LSB status code {unknown_code:?} should report unknown"
        );
    }
    assert!(
        !query_failed_reason_for(Some(crate::service::manager::ServiceManagerKind::Sysvinit))
            .contains("systemctl")
    );
    assert_eq!(
        sysvinit_script_names("NetworkManager.service"),
        Some(["network-manager", "NetworkManager", "networkmanager"].as_slice())
    );
    assert_eq!(
        sysvinit_script_names("systemd-resolved.service"),
        Some(["systemd-resolved"].as_slice())
    );
    assert_eq!(
        sysvinit_script_names("firewalld.service"),
        Some(["firewalld"].as_slice())
    );
    assert_eq!(sysvinit_script_names("unknown.service"), None);
}

#[test]
fn sysvinit_enablement_resolves_canonical_target_and_rejects_wrong_directory_or_dangling_links() {
    let fixture = SysvFixture::new();
    fixture.service("firewalld");

    // 1. Dangling link pointing to ../old-init.d/firewalld is NOT enabled.
    let link_path = fixture.0.join("rc2.d/S02firewalld");
    std::os::unix::fs::symlink("../old-init.d/firewalld", &link_path).unwrap();
    assert_eq!(
        fixture.info(&["firewalld"], |_| Some(3)).unwrap(),
        UnitInfo {
            installed: true,
            active: false,
            enabled: false,
        }
    );

    // 2. Existing script in a different directory (../old-init.d/firewalld) is STILL not enabled.
    std::fs::create_dir_all(fixture.0.join("old-init.d")).unwrap();
    std::fs::write(fixture.0.join("old-init.d/firewalld"), "#!/bin/sh\n").unwrap();
    assert_eq!(
        fixture.info(&["firewalld"], |_| Some(3)).unwrap(),
        UnitInfo {
            installed: true,
            active: false,
            enabled: false,
        }
    );

    // 3. Differently named symlink resolving to the real installed script IS enabled.
    std::fs::remove_file(&link_path).unwrap();
    let alias_link = fixture.0.join("rc2.d/S02fw-alias");
    std::os::unix::fs::symlink("../init.d/firewalld", &alias_link).unwrap();
    assert_eq!(
        fixture.info(&["firewalld"], |_| Some(3)).unwrap(),
        UnitInfo {
            installed: true,
            active: false,
            enabled: true,
        }
    );

    // 4. Symlink chain through an init.d alias also resolves to the real installed script.
    std::fs::remove_file(&alias_link).unwrap();
    std::os::unix::fs::symlink("firewalld", fixture.0.join("init.d/fw-script-alias")).unwrap();
    std::os::unix::fs::symlink(
        "../init.d/fw-script-alias",
        fixture.0.join("rc2.d/S03fw-script-alias"),
    )
    .unwrap();
    assert_eq!(
        fixture.info(&["firewalld"], |_| Some(3)).unwrap(),
        UnitInfo {
            installed: true,
            active: false,
            enabled: true,
        }
    );

    // 5. Indeterminate symlink loop reports Unknown (None) when no valid link enables the service.
    std::fs::remove_file(fixture.0.join("rc2.d/S03fw-script-alias")).unwrap();
    std::os::unix::fs::symlink("S04loop", fixture.0.join("rc2.d/S04loop")).unwrap();
    assert!(
        fixture.info(&["firewalld"], |_| Some(3)).is_none(),
        "indeterminate startup symlink error must report Unknown"
    );
}

#[test]
fn systemd_resolved_result_distinguishes_active_enabled_inactive_and_unknown() {
    let active = systemd_resolved_result(
        Some(UnitInfo {
            installed: true,
            active: true,
            enabled: true,
        }),
        || unreachable!(),
    );
    assert_eq!(active.status, crate::check::model::Status::Warning);
    assert_eq!(active.service_active, Some(true));

    let enabled_only = systemd_resolved_result(
        Some(UnitInfo {
            installed: true,
            active: false,
            enabled: true,
        }),
        || unreachable!(),
    );
    assert_eq!(enabled_only.status, crate::check::model::Status::Warning);
    assert_eq!(enabled_only.service_active, Some(false));

    let inactive = systemd_resolved_result(
        Some(UnitInfo {
            installed: false,
            active: false,
            enabled: false,
        }),
        || unreachable!(),
    );
    assert_eq!(inactive.status, crate::check::model::Status::Pass);
    assert_eq!(inactive.service_active, Some(false));

    let unknown = systemd_resolved_result(None, || "query failed".into());
    assert_eq!(unknown.status, crate::check::model::Status::Unknown);
    assert_eq!(unknown.service_active, None);
}
