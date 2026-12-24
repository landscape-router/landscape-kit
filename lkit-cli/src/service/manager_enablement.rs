use super::{Registration, RegistrationKind, ServiceBefore, ServiceManagerKind};
use crate::deployment::plan::InstallError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::path::{Component, Path};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SystemdStartupLinks {
    pub version: u32,
    pub boot_id: String,
    pub persistent: Vec<String>,
    pub runtime: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Enablement {
    pub enabled: bool,
    pub systemd_links: Option<SystemdStartupLinks>,
}

fn invalid() -> InstallError {
    InstallError::CorruptedTransaction("invalid service enablement snapshot".into())
}

fn same_boot_id(left: &str, right: &str) -> bool {
    uuid::Uuid::parse_str(left)
        .ok()
        .zip(uuid::Uuid::parse_str(right).ok())
        .is_some_and(|(left, right)| left == right)
}

pub(crate) fn validate_membership(name: &str) -> Result<(), InstallError> {
    let unit = name
        .strip_suffix(".wants")
        .or_else(|| name.strip_suffix(".requires"))
        .ok_or_else(invalid)?;
    let mut components = Path::new(unit).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.chars().any(char::is_control)
        || name.contains('/')
    {
        return Err(invalid());
    }
    Ok(())
}

impl SystemdStartupLinks {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        if self.version != 1 || uuid::Uuid::parse_str(&self.boot_id).is_err() {
            return Err(invalid());
        }
        for members in [&self.persistent, &self.runtime] {
            let mut seen = BTreeSet::new();
            for name in members {
                validate_membership(name)?;
                if !seen.insert(name) {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
}

impl Enablement {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        if let Some(links) = &self.systemd_links {
            links.validate()?;
            if self.enabled != (!links.persistent.is_empty() || !links.runtime.is_empty()) {
                return Err(invalid());
            }
        }
        Ok(())
    }
    pub(crate) fn enabled_for_boot(&self, boot: &str) -> bool {
        self.systemd_links.as_ref().map_or(self.enabled, |links| {
            !links.persistent.is_empty()
                || (same_boot_id(&links.boot_id, boot) && !links.runtime.is_empty())
        })
    }
    pub(crate) fn enabled_now(&self) -> Result<bool, InstallError> {
        self.validate()?;
        if self.systemd_links.is_none() {
            return Ok(self.enabled);
        }
        Ok(self.enabled_for_boot(&crate::network::takeover::current_boot_id()?))
    }
    pub(crate) fn matches_current(&self, current: &Self) -> Result<bool, InstallError> {
        self.validate()?;
        current.validate()?;
        let Some(expected) = &self.systemd_links else {
            return Ok(self.enabled == current.enabled);
        };
        let Some(actual) = &current.systemd_links else {
            return Ok(false);
        };
        let persistent: BTreeSet<_> = expected.persistent.iter().collect();
        let runtime: BTreeSet<_> = expected
            .runtime
            .iter()
            .filter(|_| same_boot_id(&expected.boot_id, &actual.boot_id))
            .collect();
        Ok(self.enabled_for_boot(&actual.boot_id) == current.enabled
            && persistent == actual.persistent.iter().collect()
            && runtime == actual.runtime.iter().collect())
    }
}

impl ServiceBefore {
    pub(crate) fn validate_for_backend(
        &self,
        backend: ServiceManagerKind,
    ) -> Result<(), InstallError> {
        self.validate()?;
        if self.systemd_links.is_some() && backend != ServiceManagerKind::Systemd {
            return Err(invalid());
        }
        Ok(())
    }
    pub(crate) fn enablement(&self) -> Enablement {
        Enablement {
            enabled: self.enabled,
            systemd_links: self.systemd_links.clone(),
        }
    }
    pub(crate) fn enabled_now(&self) -> Result<bool, InstallError> {
        self.enablement().enabled_now()
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn matches_current_state(
        &self,
        current: &Enablement,
        active: bool,
    ) -> Result<bool, InstallError> {
        self.matches_current_state_in_boot(current, active, None, None)
    }
    pub(crate) fn matches_current_state_in_boot(
        &self,
        current: &Enablement,
        active: bool,
        before_boot_id: Option<&str>,
        current_boot_id: Option<&str>,
    ) -> Result<bool, InstallError> {
        let before_boot = before_boot_id
            .map(uuid::Uuid::parse_str)
            .transpose()
            .map_err(|_| invalid())?;
        let current_boot = current_boot_id
            .map(uuid::Uuid::parse_str)
            .transpose()
            .map_err(|_| invalid())?;
        let enablement_matches = self.enablement().matches_current(current)?;
        let before_links_boot = self
            .systemd_links
            .as_ref()
            .map(|links| uuid::Uuid::parse_str(&links.boot_id))
            .transpose()
            .map_err(|_| invalid())?;
        let current_links_boot = current
            .systemd_links
            .as_ref()
            .map(|links| uuid::Uuid::parse_str(&links.boot_id))
            .transpose()
            .map_err(|_| invalid())?;
        if let (Some(links_boot), Some(boot)) = (before_links_boot, before_boot)
            && links_boot != boot
        {
            return Err(invalid());
        }
        if let (Some(links_boot), Some(boot)) = (current_links_boot, current_boot)
            && links_boot != boot
        {
            return Err(invalid());
        }
        let same_boot = match (before_links_boot, current_links_boot) {
            (Some(before), Some(now)) => before == now,
            _ => before_boot
                .zip(current_boot)
                .is_none_or(|(before, now)| before == now),
        };
        // Active state is a fact about one kernel boot. A definition-only repair
        // never starts/stops the service to replay activity from an expired boot.
        Ok(enablement_matches && (!same_boot || self.active == active))
    }
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        self.enablement().validate()?;
        if self.systemd_links.is_some()
            && self.registration.kind == RegistrationKind::Missing
            && self.enabled
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExactEnabled {
    version: u32,
    enabled: bool,
    systemd_links: SystemdStartupLinks,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum EnabledWire {
    Legacy(bool),
    Exact(ExactEnabled),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    registration: Registration,
    enabled: EnabledWire,
    active: bool,
}

impl Serialize for ServiceBefore {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        let enabled = match &self.systemd_links {
            Some(links) => EnabledWire::Exact(ExactEnabled {
                version: 1,
                enabled: self.enabled,
                systemd_links: links.clone(),
            }),
            None => EnabledWire::Legacy(self.enabled),
        };
        Wire {
            registration: self.registration.clone(),
            enabled,
            active: self.active,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ServiceBefore {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = Wire::deserialize(deserializer)?;
        let (enabled, systemd_links) = match wire.enabled {
            EnabledWire::Legacy(enabled) => (enabled, None),
            EnabledWire::Exact(exact) => {
                if exact.version != 1 {
                    return Err(serde::de::Error::custom(
                        "unsupported service enablement version",
                    ));
                }
                (exact.enabled, Some(exact.systemd_links))
            }
        };
        let before = Self {
            registration: wire.registration,
            enabled,
            active: wire.active,
            systemd_links,
        };
        before.validate().map_err(serde::de::Error::custom)?;
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BOOT: &str = "11111111-1111-4111-8111-111111111111";
    const NEXT: &str = "22222222-2222-4222-8222-222222222222";
    fn before() -> ServiceBefore {
        ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some("/install/service/landscape-router.service".into()),
            },
            enabled: true,
            active: true,
            systemd_links: Some(SystemdStartupLinks {
                version: 1,
                boot_id: BOOT.into(),
                persistent: vec![],
                runtime: vec!["multi-user.target.wants".into()],
            }),
        }
    }
    #[test]
    fn exact_snapshot_roundtrips_and_old_bool_readers_reject_it() {
        let before = before();
        let value = serde_json::to_value(&before).unwrap();
        assert!(value["enabled"].is_object());
        assert!(serde_json::from_value::<bool>(value["enabled"].clone()).is_err());
        assert_eq!(
            serde_json::from_value::<ServiceBefore>(value).unwrap(),
            before
        );
        let mut legacy = before.clone();
        legacy.systemd_links = None;
        let value = serde_json::to_value(&legacy).unwrap();
        assert_eq!(value["enabled"], true);
        assert_eq!(
            serde_json::from_value::<ServiceBefore>(value).unwrap(),
            legacy
        );
    }
    #[test]
    fn runtime_enablement_expires_only_across_host_boots() {
        let mut exact = before().enablement();
        assert!(exact.enabled_for_boot(BOOT));
        assert!(!exact.enabled_for_boot(NEXT));
        exact
            .systemd_links
            .as_mut()
            .unwrap()
            .persistent
            .push("custom.target.requires".into());
        assert!(exact.enabled_for_boot(NEXT));
        let legacy = Enablement {
            enabled: true,
            systemd_links: None,
        };
        assert!(legacy.enabled_for_boot(NEXT));
    }
    #[test]
    fn state_verification_preserves_same_boot_activity_without_replaying_expired_activity() {
        let before = before();
        let current = before.enablement();
        assert!(before.matches_current_state(&current, true).unwrap());
        assert!(!before.matches_current_state(&current, false).unwrap());
        let mut rebooted = current.clone();
        let links = rebooted.systemd_links.as_mut().unwrap();
        links.boot_id = NEXT.into();
        links.runtime.clear();
        rebooted.enabled = false;
        assert!(before.matches_current_state(&rebooted, false).unwrap());
        assert!(before.matches_current_state(&rebooted, true).unwrap());
        let mut legacy = before;
        legacy.systemd_links = None;
        assert!(!legacy.matches_current_state(&current, false).unwrap());
    }
    #[test]
    fn enabled_boolean_does_not_hide_runtime_promoted_to_persistent() {
        let before = before().enablement();
        let mut current = before.clone();
        let links = current.systemd_links.as_mut().unwrap();
        links.persistent = std::mem::take(&mut links.runtime);
        assert!(before.enabled && current.enabled);
        assert!(!before.matches_current(&current).unwrap());
    }
    #[test]
    fn malformed_or_unknown_facts_are_rejected() {
        for field in ["version", "boot_id", "runtime"] {
            let mut value = serde_json::to_value(before()).unwrap();
            value["enabled"]["systemd_links"][field] = match field {
                "version" => 99.into(),
                "boot_id" => "unknown".into(),
                _ => serde_json::json!(["../outside.wants"]),
            };
            assert!(serde_json::from_value::<ServiceBefore>(value).is_err());
        }
        let mut value = serde_json::to_value(before()).unwrap();
        value["enabled"]["enabled"] = false.into();
        assert!(serde_json::from_value::<ServiceBefore>(value).is_err());
    }
    #[test]
    fn non_systemd_state_verification_uses_boot_ids_for_reboot_activity() {
        let before = ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some("/install/service/landscape-router.service".into()),
            },
            enabled: false,
            active: true,
            systemd_links: None,
        };
        let same_enablement = Enablement {
            enabled: false,
            systemd_links: None,
        };
        let changed_enablement = Enablement {
            enabled: true,
            systemd_links: None,
        };
        // Same boot requires active state to match.
        assert!(
            before
                .matches_current_state_in_boot(&same_enablement, true, Some(BOOT), Some(BOOT))
                .unwrap()
        );
        assert!(
            !before
                .matches_current_state_in_boot(&same_enablement, false, Some(BOOT), Some(BOOT))
                .unwrap()
        );
        // Equivalent UUID with different hex letter case is still the same boot.
        const HEX_BOOT_LOWER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        const HEX_BOOT_UPPER: &str = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        assert!(
            !before
                .matches_current_state_in_boot(
                    &same_enablement,
                    false,
                    Some(HEX_BOOT_UPPER),
                    Some(HEX_BOOT_LOWER),
                )
                .unwrap()
        );
        assert!(
            before
                .matches_current_state_in_boot(
                    &same_enablement,
                    true,
                    Some(HEX_BOOT_UPPER),
                    Some(HEX_BOOT_LOWER),
                )
                .unwrap()
        );
        // Across a reboot, active state may change while enablement must still match.
        assert!(
            before
                .matches_current_state_in_boot(&same_enablement, false, Some(BOOT), Some(NEXT))
                .unwrap()
        );
        assert!(
            before
                .matches_current_state_in_boot(&same_enablement, true, Some(BOOT), Some(NEXT))
                .unwrap()
        );
        assert!(
            !before
                .matches_current_state_in_boot(&changed_enablement, false, Some(BOOT), Some(NEXT))
                .unwrap()
        );
        assert!(
            !before
                .matches_current_state_in_boot(&changed_enablement, true, Some(BOOT), Some(NEXT))
                .unwrap()
        );
        // Legacy snapshots without a boot id conservatively enforce same-boot activity.
        assert!(
            !before
                .matches_current_state_in_boot(&same_enablement, false, None, Some(NEXT))
                .unwrap()
        );
        assert!(
            before
                .matches_current_state_in_boot(&same_enablement, true, None, Some(NEXT))
                .unwrap()
        );
        // Malformed boot ids fail closed.
        assert!(
            before
                .matches_current_state_in_boot(
                    &same_enablement,
                    false,
                    Some("not-a-uuid"),
                    Some(NEXT)
                )
                .is_err()
        );
        assert!(
            before
                .matches_current_state_in_boot(
                    &same_enablement,
                    false,
                    Some(BOOT),
                    Some("not-a-uuid")
                )
                .is_err()
        );
    }
    #[test]
    fn systemd_state_verification_rejects_mismatched_boot_ids() {
        const HEX_BOOT_LOWER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        const HEX_BOOT_UPPER: &str = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        let before = before();
        let current = before.enablement();
        assert!(
            before
                .matches_current_state_in_boot(&current, true, Some(BOOT), Some(BOOT))
                .unwrap()
        );
        assert!(
            before
                .matches_current_state_in_boot(&current, true, Some(NEXT), Some(BOOT))
                .is_err()
        );
        assert!(
            before
                .matches_current_state_in_boot(&current, true, Some(BOOT), Some(NEXT))
                .is_err()
        );
        // Equivalent hex UUIDs differing only by case match consistently for systemd links.
        let mut mixed_before = before;
        mixed_before.systemd_links.as_mut().unwrap().boot_id = HEX_BOOT_LOWER.into();
        let mut mixed_current = mixed_before.enablement();
        mixed_current.systemd_links.as_mut().unwrap().boot_id = HEX_BOOT_UPPER.into();
        assert!(
            mixed_before
                .matches_current_state_in_boot(
                    &mixed_current,
                    true,
                    Some(HEX_BOOT_UPPER),
                    Some(HEX_BOOT_LOWER),
                )
                .unwrap()
        );
        assert!(
            !mixed_before
                .matches_current_state_in_boot(
                    &mixed_current,
                    false,
                    Some(HEX_BOOT_UPPER),
                    Some(HEX_BOOT_LOWER),
                )
                .unwrap()
        );
    }
}
