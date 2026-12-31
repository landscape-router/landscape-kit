use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(data) = std::env::var_os("LKIT_FIXTURE_AUTH_DATA") {
        return auth_fixture(Path::new(&data)).unwrap_or(ExitCode::FAILURE);
    }
    lkit_test_fixture::landscape_program::main()
}

// Only the reset-password fixture opts in. Record call kinds, never argv or stdin.
fn auth_fixture(data: &Path) -> std::io::Result<ExitCode> {
    let mut calls = std::fs::OpenOptions::new()
        .append(true)
        .open(data.join("fixture-auth.calls"))?;
    let mut args = std::env::args_os().skip(1);
    for expected in [
        OsStr::new("--config-dir"),
        data.as_os_str(),
        OsStr::new("auth"),
        OsStr::new("reset-password"),
    ] {
        if args.next().as_deref() != Some(expected) {
            writeln!(calls, "unexpected arguments")?;
            return Ok(ExitCode::FAILURE);
        }
    }
    let options = args.collect::<Vec<_>>();
    let (call, expected) = match options.as_slice() {
        [help] if help == "--help" => {
            writeln!(calls, "help")?;
            if std::env::var_os("LKIT_FIXTURE_AUTH_LEGACY").is_some() {
                println!("Options: --stdin-file <PATH>");
            } else {
                println!("Options: --stdin");
            }
            return Ok(ExitCode::SUCCESS);
        }
        [user, stdin] if user == "--user=fixture-ops" && stdin == "--stdin" => {
            ("named", "FixtureFile13\n")
        }
        [stdin] if stdin == "--stdin" => ("default", "FixtureTty13\n"),
        _ => {
            writeln!(calls, "unexpected arguments")?;
            return Ok(ExitCode::FAILURE);
        }
    };
    let mut input = String::new();
    std::io::stdin().take(64).read_to_string(&mut input)?;
    if input != expected {
        writeln!(calls, "unexpected input")?;
        return Ok(ExitCode::FAILURE);
    }
    writeln!(calls, "{call}")?;
    Ok(ExitCode::SUCCESS)
}
