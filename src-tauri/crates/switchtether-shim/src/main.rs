//! switchtether-shim — opt-in process wrapper for SwitchTether takeover.
//!
//! Invocation forms (all explicitly enabled by the user, all reversible):
//!
//! 1. VS Code Claude Code extension, setting `claudeCode.claudeProcessWrapper`:
//!    `switchtether-shim <path-to-claude> <claude args…>` — stream-json proxy.
//! 2. Codex Desktop, user environment variable `CODEX_CLI_PATH`:
//!    `switchtether-shim app-server …` — JSON-RPC proxy in front of Desktop's
//!    own bundled `codex` (other subcommands are passed straight through).
//! 3. Terminal: `switchtether-shim tty <claude|codex> [args…]` (via the
//!    `st-claude` / `st-codex` launchers) — PTY passthrough + mirror.
//!
//! Safety: if SwitchTether is not running (no attach file, connection refused,
//! bad token) the shim behaves exactly like the wrapped program. A broker
//! failure mid-session never interrupts the session.

mod broker;
mod resolve;
mod router;
mod stream;
mod tty;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use router::Dialect;

pub struct Target {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub agent: &'static str,
    pub origin: &'static str,
}

fn passthrough(program: &PathBuf, args: &[OsString]) -> ExitCode {
    match Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
    {
        Ok(s) => ExitCode::from(s.code().unwrap_or(1).clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("switchtether-shim: cannot start {}: {e}", program.display());
            ExitCode::from(127)
        }
    }
}

/// Codex accepts implicit stdio, --stdio and both spellings of --listen stdio://.
/// Only a JSON line stream can be mirrored. Leave other transports untouched.
fn codex_stdio(args: &[OsString]) -> bool {
    let Some(server) = args.iter().position(|a| a == "app-server") else {
        return false;
    };
    let mut args = args[server + 1..].iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--listen") if args.next().is_none_or(|value| value != "stdio://") => {
                return false
            }
            Some("--listen=stdio://") => {}
            Some(value) if value.starts_with("--listen=") => return false,
            Some("generate-ts" | "generate-json-schema" | "help" | "--help" | "-h" | "proxy") => {
                return false
            }
            _ => {}
        }
    }
    true
}

fn is_claude_binary(p: &std::path::Path) -> bool {
    p.is_file()
        && p.file_stem()
            .map(|s| s.to_string_lossy().to_ascii_lowercase().contains("claude"))
            .unwrap_or(false)
}

fn main() -> ExitCode {
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    argv.remove(0);

    // 3. terminal mode
    if argv.first().map(|a| a == "tty").unwrap_or(false) {
        argv.remove(0);
        return tty::run(argv);
    }

    // 1. VS Code wrapper: first argument is the extension's claude binary.
    if let Some(first) = argv.first() {
        let p = PathBuf::from(first);
        if is_claude_binary(&p) {
            let args: Vec<OsString> = argv[1..].to_vec();
            let stream_json = args
                .windows(2)
                .any(|w| w[0] == "--input-format" && w[1] == "stream-json")
                || args.iter().any(|a| a == "--input-format=stream-json");
            if !stream_json {
                return passthrough(&p, &args);
            }
            return stream::run(
                Target {
                    program: p,
                    args,
                    agent: "claude_code",
                    origin: "vscode",
                },
                Dialect::ClaudeStream,
            );
        }
    }

    // 2. Codex Desktop via CODEX_CLI_PATH.
    let Some(codex) = resolve::real_codex() else {
        eprintln!("switchtether-shim: could not locate the real codex executable (set SWITCHTETHER_REAL_CODEX)");
        return ExitCode::from(127);
    };
    if codex_stdio(&argv) {
        return stream::run(
            Target {
                program: codex,
                args: argv,
                agent: "codex",
                origin: "desktop_app",
            },
            Dialect::JsonRpc,
        );
    }
    passthrough(&codex, &argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_stdio_spellings_and_other_transports() {
        let mirrors = |args: &str| {
            codex_stdio(
                &args
                    .split_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        for args in [
            "app-server",
            "app-server --stdio",
            "app-server --listen=stdio://",
            "-c x=1 app-server --listen stdio:// --analytics-default-enabled",
        ] {
            assert!(mirrors(args), "{args}");
        }
        for args in [
            "--version",
            "app-server generate-ts",
            "app-server proxy",
            "app-server --listen",
            "app-server --listen=off",
            "app-server --listen unix://socket",
            "app-server --listen ws://127.0.0.1:1234",
        ] {
            assert!(!mirrors(args), "{args}");
        }
    }
}
