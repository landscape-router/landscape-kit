//! Per-port handoff to Landscape. The caller selects a single running manager,
//! binds the selection to the installation plan and supplies a trusted, fixed
//! backup directory. Persist the captured snapshot *before* calling apply.
//! Even a failed apply can have side effects and requires restore.

pub mod ifupdown;
pub mod networkd;
pub mod nm;

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Copy, Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Manager {
    NetworkManager,
    Networkd,
    Ifupdown,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Interface {
    pub name: String,
    /// Current MAC as observed by the network wizard in sysfs.
    pub mac: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// One WAN and zero or more LAN ports. The CLI checks the exact mapping
    /// against the plan. The manager treats all selected ports alike.
    pub ports: Vec<Interface>,
    /// The manager must also exclude the future Landscape bridge, br_lan.
    pub bridge: bool,
}

impl Selection {
    /// Pure validation, including for snapshots read from disk.
    pub fn validate(&self) -> Result<()> {
        if self.ports.is_empty() || self.bridge != (self.ports.len() > 1) {
            return Err(
                "expected one WAN port and a bridge exactly when LAN ports are selected".into(),
            );
        }
        let mut names = HashSet::new();
        let mut macs = HashSet::new();
        for port in &self.ports {
            let name = port.name.as_str();
            // The name is both a sysfs path component and a positional command argument.
            if name.is_empty()
                || name.len() > 15
                || matches!(name, "." | ".." | "lo" | "br_lan")
                || name.starts_with('-')
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                || !names.insert(name)
            {
                return Err(format!(
                    "invalid or duplicate physical interface name {name:?}"
                ));
            }
            if port.mac.len() != 17
                || !port
                    .mac
                    .split(':')
                    .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit()))
                || !macs.insert(port.mac.to_ascii_lowercase())
            {
                return Err(format!("invalid or duplicate MAC for {name}"));
            }
        }
        Ok(())
    }

    fn check_interfaces(&self) -> Result<()> {
        self.check_interfaces_at(Path::new("/sys/class/net"))
    }

    fn check_interfaces_at(&self, root: &Path) -> Result<()> {
        for port in &self.ports {
            let path = root.join(&port.name);
            let check = || -> io::Result<bool> {
                Ok(path.join("device").try_exists()?
                    && !path.join("wireless").try_exists()?
                    && !path.join("phy80211").try_exists()?
                    && fs::read_to_string(path.join("type"))?.trim() == "1"
                    && fs::read_to_string(path.join("address"))?
                        .trim()
                        .eq_ignore_ascii_case(&port.mac))
            };
            if !check().map_err(|e| format!("cannot check interface {}: {e}", port.name))? {
                return Err(format!(
                    "{} no longer matches the selected physical Ethernet interface and MAC",
                    port.name
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub selection: Selection,
    backend: Backend,
}

// A single discriminant binds the manager to its own recovery data.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Backend {
    NetworkManager(nm::Snapshot),
    Networkd(networkd::Snapshot),
    Ifupdown(ifupdown::Snapshot),
}

impl Snapshot {
    pub fn manager(&self) -> Manager {
        match &self.backend {
            Backend::NetworkManager(_) => Manager::NetworkManager,
            Backend::Networkd(_) => Manager::Networkd,
            Backend::Ifupdown(_) => Manager::Ifupdown,
        }
    }

    pub fn capture(manager: Manager, selection: Selection, backup: &Path) -> Result<Self> {
        selection.validate()?;
        check_backup_path(backup)?;
        selection.check_interfaces()?;
        for port in &selection.ports {
            let link = run("ip", &["-j", "link", "show", "dev", &port.name])?;
            let links: Vec<serde_json::Value> =
                serde_json::from_str(&link).map_err(|e| e.to_string())?;
            if links.len() != 1
                || links[0]
                    .get("permaddr")
                    .and_then(|v| v.as_str())
                    .is_some_and(|mac| !mac.eq_ignore_ascii_case(&port.mac))
            {
                return Err(format!("{} must use its permanent MAC address", port.name));
            }
        }
        let backend = match manager {
            Manager::NetworkManager => Backend::NetworkManager(nm::capture(&selection, backup)?),
            Manager::Networkd => Backend::Networkd(networkd::capture(&selection, backup)?),
            Manager::Ifupdown => Backend::Ifupdown(ifupdown::capture(&selection, backup)?),
        };
        let snapshot = Self { selection, backend };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Pure validation. Never consult the host to decide whether a record can be loaded.
    pub fn validate(&self) -> Result<()> {
        self.selection.validate()?;
        match &self.backend {
            Backend::NetworkManager(s) => nm::validate(&self.selection, s),
            Backend::Networkd(s) => networkd::validate(&self.selection, s),
            Backend::Ifupdown(s) => ifupdown::validate(&self.selection, s),
        }
    }

    fn check_live(&self) -> Result<()> {
        self.validate()?;
        self.selection.check_interfaces()
    }

    /// Called before Landscape starts. Inspect residual configuration without
    /// flushing any addresses or routes left behind by the manager.
    pub fn apply(&self, backup: &Path) -> Result<()> {
        check_backup_path(backup)?;
        self.check_live()?;
        match &self.backend {
            Backend::NetworkManager(s) => nm::apply(&self.selection, s, backup),
            Backend::Networkd(s) => networkd::apply(&self.selection, s, backup),
            Backend::Ifupdown(s) => ifupdown::apply(&self.selection, s, backup),
        }?;
        self.verify()?;
        for port in &self.selection.ports {
            let addresses = run("ip", &["-j", "address", "show", "dev", &port.name])?;
            check_addresses(port, &addresses)?;
        }
        for family in ["-4", "-6"] {
            let routes = run(
                "ip",
                &[
                    "-j", family, "route", "show", "table", "all", "exact", "default",
                ],
            )?;
            check_default_routes(&self.selection, &routes)
                .map_err(|e| format!("ip {family} route: {e}"))?;
        }
        Ok(())
    }

    /// Safe while Landscape is running, including after a reboot.
    pub fn verify(&self) -> Result<()> {
        self.check_live()?;
        match &self.backend {
            Backend::NetworkManager(s) => nm::verify(&self.selection, s),
            Backend::Networkd(s) => networkd::verify(&self.selection, s),
            Backend::Ifupdown(s) => ifupdown::verify(&self.selection, s),
        }
    }

    /// Read-only checks while Landscape is still running. Recovery itself must
    /// also handle partial handoffs, so these stricter checks are uninstall-only.
    pub fn check_restore(&self, backup: &Path) -> Result<()> {
        check_backup_path(backup)?;
        match &self.backend {
            Backend::Ifupdown(s) => ifupdown::check_restore(&self.selection, s, backup),
            Backend::Networkd(s) => networkd::check_restore(s),
            Backend::NetworkManager(s) => nm::check_restore(s),
        }
    }

    /// The caller stops Landscape and removes its own configuration first.
    pub fn restore(&self, backup: &Path) -> Result<()> {
        check_backup_path(backup)?;
        self.check_live()?;
        match &self.backend {
            Backend::NetworkManager(s) => nm::restore(&self.selection, s, backup),
            Backend::Networkd(s) => networkd::restore(&self.selection, s, backup),
            Backend::Ifupdown(s) => ifupdown::restore(&self.selection, s, backup),
        }
    }
}

fn checksum(path: &Path) -> Result<String> {
    if !fs::symlink_metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .is_file()
        || fs::canonicalize(path).map_err(|e| e.to_string())? != path
    {
        return Err(format!("unsafe file {}", path.display()));
    }
    let output = run(
        "sha256sum",
        &["--", path.to_str().ok_or("non-UTF8 file path")?],
    )?;
    output
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or("missing file checksum".into())
}

fn check_backup_path(backup: &Path) -> Result<()> {
    if !backup.is_absolute()
        || backup.file_name().is_none()
        || backup
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("expected an absolute host network backup directory".into());
    }
    Ok(())
}

fn check_addresses(port: &Interface, json: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Link {
        ifname: String,
        address: String,
        addr_info: Vec<Address>,
    }
    #[derive(Deserialize)]
    struct Address {
        family: String,
        local: IpAddr,
    }
    let links: Vec<Link> = serde_json::from_str(json)
        .map_err(|e| format!("invalid ip address output for {}: {e}", port.name))?;
    let [link] = links.as_slice() else {
        return Err(format!("expected exactly one interface for {}", port.name));
    };
    if link.ifname != port.name || !link.address.eq_ignore_ascii_case(&port.mac) {
        return Err(format!(
            "interface identity changed during handoff of {}",
            port.name
        ));
    }
    for addr in &link.addr_info {
        if !matches!((addr.family.as_str(), addr.local), ("inet6", IpAddr::V6(ip)) if ip.is_unicast_link_local())
        {
            return Err(format!(
                "{} still has address {} after handoff",
                port.name, addr.local
            ));
        }
    }
    Ok(())
}

fn check_default_routes(selection: &Selection, json: &str) -> Result<()> {
    // Query all tables without a 'dev' filter so an ECMP route cannot hide
    // a selected port inside one of its nexthops.
    #[derive(Deserialize)]
    struct Route {
        dst: String,
        dev: Option<String>,
        #[serde(default)]
        nexthops: Vec<NextHop>,
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    #[derive(Deserialize)]
    struct NextHop {
        dev: String,
    }
    let routes: Vec<Route> =
        serde_json::from_str(json).map_err(|e| format!("invalid default route output: {e}"))?;
    for route in routes {
        if !matches!(route.dst.as_str(), "default" | "0.0.0.0/0" | "::/0") {
            return Err(format!(
                "unexpected destination in default routes: {}",
                route.dst
            ));
        }
        if route.dev.is_none()
            && route.nexthops.is_empty()
            && !matches!(
                route.kind.as_deref(),
                Some("blackhole" | "prohibit" | "unreachable" | "throw")
            )
        {
            return Err("cannot determine the interface of a default route".into());
        }
        for dev in route
            .dev
            .iter()
            .chain(route.nexthops.iter().map(|hop| &hop.dev))
        {
            if dev.is_empty() {
                return Err("empty default route interface".into());
            }
            if selection.ports.iter().any(|port| &port.name == dev) {
                return Err(format!("{dev} still has a default route after handoff"));
            }
        }
    }
    Ok(())
}

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// Run a trusted manager tool directly with a 30 s deadline and a 4 MiB
/// stdout limit. Preserve whitespace. Never copy configuration, command
/// arguments or tool output into errors persisted by the transaction.
pub fn run(program: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;

    // Drain the pipe while waiting. Delay reaping until EOF so even if a
    // descendant holds stdout open, the group leader's PID stays reserved.
    let mut output = Vec::new();
    let mut wait = || -> io::Result<std::process::ExitStatus> {
        let start = Instant::now();
        let mut stdout = child.stdout.take().expect("piped stdout");
        // SAFETY: stdout owns the read end of the newly created pipe.
        if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = [0; 8192];
        let mut eof = false;
        while start.elapsed() < COMMAND_TIMEOUT {
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        if output.len() + n > OUTPUT_LIMIT {
                            return Err(io::Error::other("stdout exceeded 4 MiB"));
                        }
                        output.extend_from_slice(&buffer[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            if eof && let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out after 30 seconds",
        ))
    };
    let status = match wait() {
        Ok(status) => status,
        Err(e) => {
            // SAFETY: the unreaped child leads its own process group.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program} failed: {e}"));
        }
    };
    if !status.success() {
        return Err(format!("{program} failed with {status}"));
    }
    String::from_utf8(output).map_err(|_| format!("{program} returned invalid UTF-8"))
}

const OWNED_MODE: u32 = 0o644;

// Adapters supply fixed paths below trusted, administrator-owned directories.
// Reject path redirection. The caller serializes handoff and recovery.
fn parent_dir(path: &Path) -> io::Result<&Path> {
    let dir = path
        .parent()
        .filter(|_| path.is_absolute() && path.file_name().is_some())
        .ok_or_else(|| io::Error::other("expected an absolute configuration file path"))?;
    if dir.canonicalize()? != dir {
        return Err(io::Error::other("redirected configuration directory"));
    }
    Ok(dir)
}

fn publish_new(tmp: &Path, path: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let from = CString::new(tmp.as_os_str().as_bytes())?;
    let to = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated paths remain live throughout the syscall.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Publish a complete, non-secret manager drop-in without replacing any entry.
/// A directory sync error after publication still requires guarded rollback.
pub fn create_owned(path: &Path, content: &[u8]) -> Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let create = || -> io::Result<()> {
        let dir = parent_dir(path)?;
        let tmp = dir.join(format!(
            ".lkit-{}-{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| {
            file.write_all(content)?;
            file.set_permissions(fs::Permissions::from_mode(OWNED_MODE))?;
            file.sync_all()?;
            // A setgid directory can change the owner group at creation.
            // Do not publish any file that guarded recovery would reject.
            matching_file(&tmp, content)?;
            publish_new(&tmp, path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(tmp);
            return Err(error);
        }
        File::open(dir)?.sync_all()
    };
    create().map_err(|e| format!("cannot create {}: {e}", path.display()))
}

fn matching_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let drift = || io::Error::other("manager configuration has changed");
    let before = path.symlink_metadata()?;
    if !before.is_file() {
        return Err(drift());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: these calls only query the effective credentials of this process.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != OWNED_MODE
        || meta.uid() != uid
        || meta.gid() != gid
        || meta.len() != content.len() as u64
        || meta.dev() != before.dev()
        || meta.ino() != before.ino()
    {
        return Err(drift());
    }
    let mut bytes = Vec::new();
    file.take(meta.len() + 1).read_to_end(&mut bytes)?;
    let after = path.symlink_metadata()?;
    if bytes != content
        || meta.dev() != after.dev()
        || meta.ino() != after.ino()
        || meta.ctime() != after.ctime()
        || meta.ctime_nsec() != after.ctime_nsec()
    {
        return Err(drift());
    }
    Ok(())
}

/// The expected regular file, metadata and exact bytes must all be present.
pub fn check_owned(path: &Path, content: &[u8]) -> Result<()> {
    parent_dir(path)
        .and_then(|_| matching_file(path, content))
        .map_err(|e| format!("cannot verify {}: {e}", path.display()))
}

/// Idempotent for interrupted handoff and recovery. Preserve drift for review.
/// As with the other file helpers, assume no concurrent privileged writer
/// between the final identity check and unlink.
pub fn remove_owned(path: &Path, content: &[u8]) -> Result<()> {
    let remove = || -> io::Result<()> {
        let dir = parent_dir(path)?;
        matching_file(path, content)?;
        fs::remove_file(path)?;
        File::open(dir)?.sync_all()
    };
    match remove() {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn selection() -> Selection {
        Selection {
            ports: vec![Interface {
                name: "eth0".into(),
                mac: "02:AB:00:00:00:01".into(),
            }],
            bridge: false,
        }
    }

    #[test]
    fn selection_requires_unambiguous_physical_ports() {
        let mut sel = selection();
        sel.validate().unwrap();
        for name in [
            "",
            ".",
            "..",
            "lo",
            "br_lan",
            "-a",
            "a/b",
            "a b",
            "eth*",
            "网卡",
            "1234567890123456",
        ] {
            sel.ports[0].name = name.into();
            assert!(sel.validate().is_err(), "{name:?}");
        }
        sel.ports[0].name = "en-p_1.12".into();
        for mac in [
            "",
            "1:22:33:44:55:66",
            "02:ab:00:00:00:0g",
            "02-ab-00-00-00-01",
        ] {
            sel.ports[0].mac = mac.into();
            assert!(sel.validate().is_err(), "{mac:?}");
        }
        let mut sel = selection();
        sel.bridge = true;
        assert!(sel.validate().is_err());
        sel.ports.push(Interface {
            name: "eth1".into(),
            mac: "02:ab:00:00:00:01".into(),
        });
        assert!(sel.validate().is_err());
        sel.ports[1].mac = "02:ab:00:00:00:02".into();
        sel.validate().unwrap();
        sel.ports[1].name = "eth0".into();
        assert!(sel.validate().is_err());
        sel.ports.clear();
        sel.bridge = false;
        assert!(sel.validate().is_err());
    }

    #[test]
    fn disk_records_reject_unknown_fields_and_unsafe_backup_paths() {
        let mut data = serde_json::to_value(selection()).unwrap();
        data["ports"][0]["path"] = "/tmp".into();
        assert!(serde_json::from_value::<Selection>(data).is_err());
        for path in ["/", "relative", "/backup/../etc"] {
            assert!(check_backup_path(Path::new(path)).is_err());
        }
        check_backup_path(Path::new("/backup/hostnet")).unwrap();
    }

    #[test]
    fn handoff_allows_only_ipv6_link_local_on_the_expected_port() {
        let sel = selection();
        let port = &sel.ports[0];
        let check = |info: serde_json::Value| {
            let json = serde_json::json!([{
                "ifname": "eth0", "address": "02:ab:00:00:00:01", "addr_info": info
            }]);
            check_addresses(port, &json.to_string())
        };
        check(serde_json::json!([])).unwrap();
        check(serde_json::json!([{"family":"inet6", "local":"fe80::1"}])).unwrap();
        for (family, local) in [
            ("inet", "169.254.1.1"),
            ("inet", "192.0.2.1"),
            ("inet6", "2001:db8::1"),
            ("inet6", "fd00::1"),
            ("inet", "fe80::1"),
            ("inet6", "bad"),
        ] {
            assert!(check(serde_json::json!([{"family": family, "local": local}])).is_err());
        }
        for json in [
            "[]",
            "[{}]",
            r#"[{"ifname":"eth0","address":"02:ab:00:00:00:02","addr_info":[]}]"#,
        ] {
            assert!(check_addresses(port, json).is_err());
        }
    }

    #[test]
    fn handoff_checks_all_default_nexthops_and_leaves_other_ports_alone() {
        let sel = selection();
        check_default_routes(&sel, "[]").unwrap();
        check_default_routes(
            &sel,
            r#"[{"dst":"default","dev":"eth1"},{"dst":"default","type":"blackhole"}]"#,
        )
        .unwrap();
        for json in [
            r#"[{"dst":"default","dev":"eth0","table":101}]"#,
            r#"[{"dst":"::/0","nexthops":[{"dev":"eth1"},{"dev":"eth0"}]}]"#,
            r#"[{"dst":"0.0.0.0/0","nhid":3}]"#,
            r#"[{"dst":"default","nexthops":[{}]}]"#,
            "[{}]",
            "not json",
        ] {
            assert!(check_default_routes(&sel, json).is_err(), "{json}");
        }
    }

    fn with_temp_dir(test: impl FnOnce(&Path)) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "lkit-ownership-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        test(&dir);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_identity_rejects_replacement_and_missing_physical_device() {
        with_temp_dir(|root| {
            let sel = selection();
            let port = root.join("eth0");
            fs::create_dir(&port).unwrap();
            fs::write(port.join("type"), "1\n").unwrap();
            fs::write(port.join("address"), "02:ab:00:00:00:01\n").unwrap();
            assert!(sel.check_interfaces_at(root).is_err());
            fs::create_dir(port.join("device")).unwrap();
            sel.check_interfaces_at(root).unwrap();
            fs::write(port.join("address"), "02:ab:00:00:00:02\n").unwrap();
            assert!(sel.check_interfaces_at(root).is_err());
        });
    }

    #[test]
    fn drop_in_is_exclusive_and_preserves_drift() {
        with_temp_dir(|dir| {
            let file = dir.join("managed.conf");
            let expected = b"owned\n";
            remove_owned(&file, expected).unwrap();
            assert!(check_owned(&file, expected).is_err());
            create_owned(&file, expected).unwrap();
            assert!(create_owned(&file, b"overwrite").is_err());
            check_owned(&file, expected).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(remove_owned(&file, expected).is_err());
            fs::set_permissions(&file, fs::Permissions::from_mode(OWNED_MODE)).unwrap();
            fs::write(&file, b"other\n").unwrap();
            assert!(remove_owned(&file, expected).is_err());
            assert_eq!(fs::read(&file).unwrap().as_slice(), b"other\n");
            fs::write(&file, expected).unwrap();
            remove_owned(&file, expected).unwrap();
            remove_owned(&file, expected).unwrap();
            assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
            symlink("dangling", &file).unwrap();
            assert!(create_owned(&file, expected).is_err());
            assert!(remove_owned(&file, expected).is_err());
            assert!(file.is_symlink());
        });
    }
}
