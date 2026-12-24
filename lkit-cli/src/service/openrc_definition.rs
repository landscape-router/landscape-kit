//! Pure OpenRC renderers, also consumed by the Alpine VM fixture generator.

use std::path::Path;

pub(crate) const ROUTER_SCRIPT_NAME: &str = "landscape-router.service";
pub(crate) const LKIT_DAEMON_SCRIPT_NAME: &str = "lkit.service";

pub(crate) fn render_router_script(canonical_root: &Path) -> String {
    let root = canonical_root.display();
    let quoted_root = shell_quote(&root.to_string());
    let command = shell_quote(&format!("{root}/current/landscape-webserver"));
    let data_dir = shell_quote(&format!("{root}/data"));
    let web_dir = shell_quote(&format!("{root}/current/static"));
    let command_args = shell_quote(&format!("--config-dir {data_dir} --web {web_dir}"));
    format!(
        r#"#!/sbin/openrc-run

name="Landscape Router"
description="Landscape webserver reverse proxy"

depend() {{
    need cgroups
    use {LKIT_DAEMON_SCRIPT_NAME}
    after {LKIT_DAEMON_SCRIPT_NAME}
}}

command={command}
command_args={command_args}
command_user="root"
pidfile="/run/landscape-router.pid"

start() {{
    /usr/local/bin/lkit network startup-check || return 1
    ebegin "Starting Landscape"
    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background --exec "${{command}}" -- --config-dir {data_dir} --web {web_dir}
    eend $?
}}

stop() {{
    ebegin "Stopping Landscape"
    if [ -f /run/landscape-router.pid ] || [ -L /run/landscape-router.pid ]; then
        _pid=''
        read -r _pid 2>/dev/null < /run/landscape-router.pid || true
        _ok=0
        case "${{_pid}}" in
            ''|0*|*[!0-9]*) ;;
            *)
                _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
                _exe=${{_exe%' (deleted)'}}
                _root={quoted_root}
                _real=$(readlink -f "${{command}}" 2>/dev/null) || _real=''
                _real_root=$(readlink -f "${{_root}}" 2>/dev/null) || _real_root=''
                _real_releases=$(readlink -f "${{_root}}/releases" 2>/dev/null) || _real_releases=''
                if [ -n "${{_exe}}" ]; then
                    if [ "${{_exe}}" = "${{command}}" ]; then
                        _ok=1
                    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
                        _ok=1
                    else
                        for _r in "${{_root}}/releases" "${{_real_root:+${{_real_root}}/releases}}" "${{_real_releases}}"; do
                            [ -n "${{_r}}" ] || continue
                            _prefix="${{_r}}/"
                            _rel=${{_exe#"${{_prefix}}"}}
                            if [ "${{_rel}}" != "${{_exe}}" ]; then
                                _ver=${{_rel%"/landscape-webserver"}}
                                if [ "${{_ver}}" != "${{_rel}}" ]; then
                                    case "${{_ver}}" in
                                        ''|.|..|*/*) ;;
                                        *) _ok=1 ;;
                                    esac
                                fi
                            fi
                        done
                    fi
                fi
                ;;
        esac
        [ "${{_ok}}" = 1 ] || rm -f /run/landscape-router.pid
    fi
    EINFO_VERBOSE=no start-stop-daemon --stop --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && rm -f /run/landscape-router.pid
    eend $?
}}
"#
    )
}

pub(crate) fn render_lkit_script(binary: &Path) -> String {
    let command = shell_quote(&binary.display().to_string());
    format!(
        r#"#!/sbin/openrc-run

name="lkit"
description="lkit resident daemon"

command={command}
command_args="daemon --supervise"
command_user="root"
pidfile="/run/lkit.pid"

start() {{
    ebegin "Starting lkit daemon"
    (umask 077; touch /var/log/lkit.log) || return 1
    chmod 0600 /var/log/lkit.log || return 1
    start-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --stdout /var/log/lkit.log --stderr /var/log/lkit.log --exec "${{command}}" -- daemon --supervise
    eend $?
}}

stop() {{
    ebegin "Stopping lkit daemon"
    if [ -f /run/lkit.pid ] || [ -L /run/lkit.pid ]; then
        _pid=''
        read -r _pid 2>/dev/null < /run/lkit.pid || true
        _ok=0
        case "${{_pid}}" in
            ''|0*|*[!0-9]*) ;;
            *)
                _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
                _exe=${{_exe%' (deleted)'}}
                _real=$(readlink -f "${{command}}" 2>/dev/null) || _real=''
                _exe_ok=0
                if [ -n "${{_exe}}" ]; then
                    if [ "${{_exe}}" = "${{command}}" ]; then
                        _exe_ok=1
                    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
                        _exe_ok=1
                    fi
                fi
                if [ "${{_exe_ok}}" = 1 ] && tr '\0' '\n' 2>/dev/null < "/proc/${{_pid}}/cmdline" | grep -Fx -- 'daemon' >/dev/null 2>&1; then
                    _ok=1
                fi
                ;;
        esac
        [ "${{_ok}}" = 1 ] || rm -f /run/lkit.pid
    fi
    EINFO_VERBOSE=no start-stop-daemon --stop --pidfile /run/lkit.pid --retry TERM/forever/1 && rm -f /run/lkit.pid
    eend $?
}}
"#
    )
}

pub(crate) fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-')
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}
