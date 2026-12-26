use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

// A parallel fork can inherit a writable handle to a freshly generated
// executable and cause ETXTBSY. Only create links to the checked-in script.
pub fn fake_ifup(root: &Path, exit_code: i32) -> PathBuf {
    let tool = root.join(format!("ifup-{exit_code}"));
    symlink(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/ifup"),
        &tool,
    )
    .unwrap();
    tool
}
