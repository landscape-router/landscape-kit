//! Pure OpenRC renderers, also consumed by the Alpine VM fixture generator.

use std::path::Path;

pub(crate) const ROUTER_SCRIPT_NAME: &str = "landscape-router.service";
pub(crate) const LKIT_DAEMON_SCRIPT_NAME: &str = "lkit.service";

pub(crate) fn render_router_script(canonical_root: &Path) -> String {
    let root = canonical_root.display().to_string();
    let quoted_root = shell_quote(&root);
    let cmdline_root = shell_quote(&root.replace('\n', "\x01"));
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
    _pf='/run/landscape-router.pid'
    if [ ! -e "${{_pf}}" ] && [ ! -L "${{_pf}}" ]; then
        eend 0
        return 0
    fi
    if [ -L "${{_pf}}" ] && [ ! -e "${{_pf}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if [ -L "${{_pf}}" ]; then
        eend 1
        return 1
    fi
    if [ ! -f "${{_pf}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if [ ! -r "${{_pf}}" ]; then
        eend 1
        return 1
    fi
    _pid=''
    IFS= read -r _pid < "${{_pf}}" 2>/dev/null || [ -n "${{_pid}}" ] || true
    case "${{_pid}}" in
        ''|0*|*[!0-9]*)
            rm -f "${{_pf}}" || {{ eend 1; return 1; }}
            eend 0
            return 0
            ;;
    esac
    if [ ! -d /proc/1 ] && [ ! -e /proc/self ]; then
        eend 1
        return 1
    fi
    if [ ! -d "/proc/${{_pid}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
    _cmdline_ok=1
    _cmdline=$( (tr '\n\000' '\001\n' < "/proc/${{_pid}}/cmdline" && printf x) 2>/dev/null ) || _cmdline_ok=0
    if [ -z "${{_exe}}" ] || [ "${{_cmdline_ok}}" != 1 ]; then
        if [ ! -d "/proc/${{_pid}}" ]; then
            rm -f "${{_pf}}" || {{ eend 1; return 1; }}
            eend 0
            return 0
        fi
        eend 1
        return 1
    fi
    _exe=${{_exe%' (deleted)'}}
    _cmdline=${{_cmdline%x}}
    _root={quoted_root}
    _cmd_root={cmdline_root}
    _real=$(readlink -f "${{command}}" 2>/dev/null) || _real=''
    _real_root=$(readlink -f "${{_root}}" 2>/dev/null) || _real_root=''
    _real_releases=$(readlink -f "${{_root}}/releases" 2>/dev/null) || _real_releases=''
    _exe_ok=0
    if [ "${{_exe}}" = "${{command}}" ]; then
        _exe_ok=1
    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
        _exe_ok=1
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
                        *) _exe_ok=1 ;;
                    esac
                fi
            fi
        done
    fi
    _nl='
'
    case "${{_cmdline}}" in
        *"${{_nl}}"*) _args=${{_cmdline#*"${{_nl}}"}} ;;
        *) _args='' ;;
    esac
    _ok=0
    if [ "${{_exe_ok}}" = 1 ]; then
        _expected_args="--config-dir${{_nl}}${{_cmd_root}}/data${{_nl}}--web${{_nl}}${{_cmd_root}}/current/static${{_nl}}"
        if [ "${{_args}}" = "${{_expected_args}}" ]; then
            _ok=1
        elif [ -n "${{_real_root}}" ] && [ "${{_args}}" = "--config-dir${{_nl}}${{_real_root}}/data${{_nl}}--web${{_nl}}${{_real_root}}/current/static${{_nl}}" ]; then
            _ok=1
        fi
    fi
    if [ "${{_ok}}" != 1 ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if ! EINFO_VERBOSE=no start-stop-daemon --stop --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && [ -d "/proc/${{_pid}}" ]; then
        eend 1
        return 1
    fi
    rm -f "${{_pf}}" || {{ eend 1; return 1; }}
    eend 0
    return 0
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
    _pf='/run/lkit.pid'
    if [ ! -e "${{_pf}}" ] && [ ! -L "${{_pf}}" ]; then
        eend 0
        return 0
    fi
    if [ -L "${{_pf}}" ] && [ ! -e "${{_pf}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if [ -L "${{_pf}}" ]; then
        eend 1
        return 1
    fi
    if [ ! -f "${{_pf}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if [ ! -r "${{_pf}}" ]; then
        eend 1
        return 1
    fi
    _pid=''
    IFS= read -r _pid < "${{_pf}}" 2>/dev/null || [ -n "${{_pid}}" ] || true
    case "${{_pid}}" in
        ''|0*|*[!0-9]*)
            rm -f "${{_pf}}" || {{ eend 1; return 1; }}
            eend 0
            return 0
            ;;
    esac
    if [ ! -d /proc/1 ] && [ ! -e /proc/self ]; then
        eend 1
        return 1
    fi
    if [ ! -d "/proc/${{_pid}}" ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
    _cmdline_ok=1
    _cmdline=$( (tr '\n\000' '\001\n' < "/proc/${{_pid}}/cmdline" && printf x) 2>/dev/null ) || _cmdline_ok=0
    if [ -z "${{_exe}}" ] || [ "${{_cmdline_ok}}" != 1 ]; then
        if [ ! -d "/proc/${{_pid}}" ]; then
            rm -f "${{_pf}}" || {{ eend 1; return 1; }}
            eend 0
            return 0
        fi
        eend 1
        return 1
    fi
    _exe=${{_exe%' (deleted)'}}
    _cmdline=${{_cmdline%x}}
    _real=$(readlink -f "${{command}}" 2>/dev/null) || _real=''
    _exe_ok=0
    if [ "${{_exe}}" = "${{command}}" ]; then
        _exe_ok=1
    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
        _exe_ok=1
    fi
    _nl='
'
    case "${{_cmdline}}" in
        *"${{_nl}}"*) _args=${{_cmdline#*"${{_nl}}"}} ;;
        *) _args='' ;;
    esac
    _ok=0
    if [ "${{_exe_ok}}" = 1 ] && [ "${{_args}}" = "daemon${{_nl}}--supervise${{_nl}}" ]; then
        _ok=1
    fi
    if [ "${{_ok}}" != 1 ]; then
        rm -f "${{_pf}}" || {{ eend 1; return 1; }}
        eend 0
        return 0
    fi
    if ! EINFO_VERBOSE=no start-stop-daemon --stop --pidfile /run/lkit.pid --retry TERM/forever/1 && [ -d "/proc/${{_pid}}" ]; then
        eend 1
        return 1
    fi
    rm -f "${{_pf}}" || {{ eend 1; return 1; }}
    eend 0
    return 0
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
