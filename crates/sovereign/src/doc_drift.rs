// Drift tests between the runbook and the CLI.
//
// The operations runbook is the document the on-call reads at 3am.
// It tells them which command to run. If a command in it does not
// exist, the on-call runs it, gets "unrecognized subcommand", and
// loses the minutes they needed to fix a expiring certificate.
//
// That is a real failure mode, not a documentation nit — so it is
// tested.
//
// The rule: every `sovereign ...` command in a bash code block of
// the runbook must exist in the CLI, unless the section is explicitly
// marked as not built yet.

use clap::CommandFactory;

/// The commands the operator-facing documents are allowed to mention
/// as "not built".
///
/// A section that says "Not built yet (V1)" is describing the design,
/// not the build. Those commands are exempt — but the exemption has
/// to be *visible*, so a reader (or a future implementer) knows.
const NOT_BUILT_MARKER: &str = "not built yet";

/// The documents operators follow, relative to the crate.
///
/// The runbook is the 3am document; the deployment guide is the
/// "I am setting this up" document. Both tell the operator to run
/// commands, so both can drift.
const DOCS: &[&str] = &[
    "../../docs/operations-runbook.md",
    "../../docs/deployment-guide.md",
];

/// Every `sovereign ...` command path mentioned in a document's bash
/// blocks, with the line it came from.
fn commands_in_doc(path: &str) -> Vec<(usize, String, Vec<String>)> {
    let body = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!("cannot read the document at {path}: {e}");
    });
    let mut out = Vec::new();

    let mut in_bash = false;
    let mut exempt = false;
    let mut block_exempt = false;

    for (i, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_bash {
                in_bash = false;
            } else if trimmed.starts_with("```bash") || trimmed.starts_with("```sh") {
                in_bash = true;
                block_exempt = exempt;
            }
            continue;
        }
        if !in_bash {
            // A heading resets the exemption: the marker belongs to
            // the section it appears in, not to the whole document.
            if trimmed.starts_with('#') {
                exempt = trimmed.to_lowercase().contains(NOT_BUILT_MARKER);
            } else if trimmed.to_lowercase().contains(NOT_BUILT_MARKER) {
                exempt = true;
            }
            continue;
        }
        // Inside a bash block.
        if line.to_lowercase().contains(NOT_BUILT_MARKER) {
            block_exempt = true;
        }
        let stripped = line.trim_start();
        if stripped.starts_with('#') {
            continue;
        }
        let Some(path) = command_path(stripped) else {
            continue;
        };
        // A block in a section marked "not built yet" describes the
        // design, not the build.
        if block_exempt {
            continue;
        }
        out.push((i + 1, line.trim().to_string(), path));
    }
    out
}

/// Every `sovereign ...` command path in the runbook.
fn commands_in_runbook() -> Vec<(usize, String, Vec<String>)> {
    commands_in_doc("../../docs/operations-runbook.md")
}

/// The command path of a `sovereign ...` shell line.
///
/// Stops at the first flag, so `sovereign service le renew --domain x`
/// yields `["service", "le", "renew"]` and not `["service", "le",
/// "renew", "--domain"]`.
fn command_path(line: &str) -> Option<Vec<String>> {
    // An inline comment is not part of the command.
    let line = match line.find('#') {
        Some(i) => &line[..i],
        None => line,
    };
    let mut tokens = line.split_whitespace();
    if tokens.next()? != "sovereign" {
        return None;
    }
    let mut path = Vec::new();
    for token in tokens {
        if token.starts_with('-') || token.contains('<') {
            break;
        }
        path.push(token.to_string());
    }
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

/// Whether a command path exists in the CLI.
fn command_exists(path: &[String]) -> bool {
    resolve(path).is_some()
}

/// The clap command for a command path, if it exists.
///
/// The path may carry positional arguments (`sovereign service status
/// nginx`); the longest prefix that names a command is the command,
/// and the rest are positionals.
fn resolve(path: &[String]) -> Option<clap::Command> {
    let mut cmd = crate::cli::Cli::command();
    let mut resolved = 0usize;
    for part in path {
        let sub = cmd
            .get_subcommands()
            .find(|s| s.get_name() == part)
            .cloned();
        match sub {
            Some(s) => {
                cmd = s;
                resolved += 1;
            }
            None => break,
        }
    }
    if resolved == 0 {
        None
    } else {
        Some(cmd)
    }
}

/// The global flags every command accepts.
///
/// `--verbose`, `--format` and friends are declared on the root
/// command and are global, so they are valid on every subcommand even
/// though they do not appear in the subcommand's own argument list.
fn global_flags() -> Vec<clap::Arg> {
    crate::cli::Cli::command()
        .get_arguments()
        .filter(|a| a.is_global_set())
        .cloned()
        .collect()
}

/// The long flags a shell line uses, with the value each one is
/// given (if any).
///
/// `--fix` is a flag with no value; `--level basic` is a flag with a
/// value; `--fix=backup_run_now` is a flag with an inline value — and
/// that last one is wrong when `--fix` is a boolean, because clap
/// rejects the extra value.
fn flags_in_line(line: &str) -> Vec<(String, Option<String>)> {
    let line = match line.find('#') {
        Some(i) => &line[..i],
        None => line,
    };
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut out = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        if !token.starts_with("--") {
            continue;
        }
        let name = token.trim_start_matches("--").to_string();
        if let Some((flag, value)) = name.split_once('=') {
            out.push((flag.to_string(), Some(value.to_string())));
            continue;
        }
        // The value is the next token, if it is not another flag.
        let next = tokens.get(i + 1);
        let value = match next {
            Some(v) if !v.starts_with('-') && !v.contains('<') => Some(v.to_string()),
            _ => None,
        };
        out.push((name, value));
    }
    out
}

/// Check the flags a command line uses against the CLI.
///
/// A command that exists but is called with a flag it does not have
/// is just as broken as a command that does not exist: the on-call
/// gets "unexpected argument" at 3am instead of a result.
fn flag_problems(path: &[String], line: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(cmd) = resolve(path) else {
        return problems;
    };
    let globals = global_flags();
    for (flag, value) in flags_in_line(line) {
        let own = cmd
            .get_arguments()
            .find(|a| a.get_long() == Some(flag.as_str()))
            .cloned();
        let global = globals
            .iter()
            .find(|a| a.get_long() == Some(flag.as_str()))
            .cloned();
        let Some(arg) = own.or(global) else {
            problems.push(format!(
                "`sovereign {}` has no `--{flag}` flag",
                path.join(" ")
            ));
            continue;
        };
        let takes_values = matches!(
            arg.get_action(),
            clap::ArgAction::Set | clap::ArgAction::Append
        );
        if let Some(value) = value {
            if !takes_values {
                problems.push(format!(
                    "`--{flag}` is a switch and takes no value, but the line passes `{value}`"
                ));
                continue;
            }
            // If the flag has a fixed set of values, the value must
            // be one of them.
            let possible: Vec<String> = arg
                .get_possible_values()
                .iter()
                .map(|p| p.get_name().to_string())
                .collect();
            if !possible.is_empty() && !value.contains('<') && !possible.contains(&value) {
                problems.push(format!(
                    "`--{flag}` does not accept `{value}` (it accepts: {})",
                    possible.join(", ")
                ));
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command the operator-facing documents tell the operator
    /// to run must exist.
    ///
    /// This is the test that would have caught the runbook sending the
    /// on-call to `sovereign certs renew` — a command that has never
    /// existed in this codebase.
    #[test]
    fn every_command_in_the_documents_exists() {
        let mut missing = Vec::new();
        for doc in DOCS {
            for (line_no, line, path) in commands_in_doc(doc) {
                if !command_exists(&path) {
                    missing.push(format!(
                        "{doc}:{line_no}: `{}` is not a command (tried `sovereign {}`)",
                        line,
                        path.join(" ")
                    ));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "the operator-facing documents tell the operator to run commands that do not exist:\n{}",
            missing.join("\n")
        );
    }

    /// Every flag the operator-facing documents pass must exist on
    /// that command.
    ///
    /// A command that exists but is called with a flag it does not
    /// have is just as broken as a missing command: the operator gets
    /// "unexpected argument" instead of a result.
    #[test]
    fn every_flag_in_the_documents_exists() {
        let mut problems = Vec::new();
        for doc in DOCS {
            for (line_no, line, path) in commands_in_doc(doc) {
                for p in flag_problems(&path, &line) {
                    problems.push(format!("{doc}:{line_no}: {p}"));
                }
            }
        }
        assert!(
            problems.is_empty(),
            "the operator-facing documents pass flags the CLI does not have:\n{}",
            problems.join("\n")
        );
    }

    /// The runbook must not be empty of commands — a test that passes
    /// because the parser found nothing is worse than no test.
    #[test]
    fn the_runbook_check_actually_finds_commands() {
        let found = commands_in_runbook();
        assert!(
            found.len() >= 20,
            "the runbook should mention many commands; the parser found only {}: {found:?}",
            found.len()
        );
    }

    /// The `service le` commands the runbook's certificate playbook
    /// depends on must exist — that playbook is the 3am path for an
    /// expiring certificate.
    #[test]
    fn the_certificate_playbook_commands_exist() {
        for path in [
            vec!["service".to_string(), "le".to_string(), "certs".to_string()],
            vec!["service".to_string(), "le".to_string(), "timer".to_string()],
            vec!["service".to_string(), "le".to_string(), "renew".to_string()],
            vec!["service".to_string(), "le".to_string(), "issue".to_string()],
            vec![
                "service".to_string(),
                "le".to_string(),
                "dns".to_string(),
                "set".to_string(),
            ],
        ] {
            assert!(
                command_exists(&path),
                "the certificate playbook needs `sovereign {}`",
                path.join(" ")
            );
        }
    }

    /// The path parser must not mistake a flag for a subcommand.
    #[test]
    fn the_path_parser_stops_at_flags() {
        assert_eq!(
            command_path("sovereign service le renew --domain example.com").unwrap(),
            vec!["service", "le", "renew"]
        );
        assert_eq!(
            command_path("sovereign doctor --fix=tls_renew_now --hostname h").unwrap(),
            vec!["doctor"]
        );
        assert_eq!(
            command_path("sovereign certs renew <hostname>").unwrap(),
            vec!["certs", "renew"]
        );
        assert!(command_path("certbot renew").is_none());
        assert!(command_path("# sovereign status").is_none());
    }
}
