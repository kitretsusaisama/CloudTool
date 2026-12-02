// P7: Natural language intent parser — fallback when no /command is used.
//
// Tries to match common phrases to bot commands. Used as a fallback
// when the user doesn't use a /command prefix.

/// A parsed intent from natural language input.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedIntent {
    pub command: String,
    pub args: Vec<String>,
    pub confidence: f32, // 0.0 - 1.0
}

/// Parse natural language text into a command intent.
///
/// Returns `None` if no pattern matches with sufficient confidence.
pub fn parse_intent(text: &str) -> Option<ParsedIntent> {
    let lower = text.trim().to_lowercase();

    // Deploy patterns
    if let Some(app) = extract_after(
        &lower,
        &["deploy ", "deploy the ", "deploy my ", "push ", "ship "],
    ) {
        return Some(ParsedIntent {
            command: "deploy".into(),
            args: vec![app],
            confidence: 0.9,
        });
    }

    // Rollback patterns
    if let Some(app) = extract_after(&lower, &["rollback ", "rollback the ", "revert ", "undo "]) {
        return Some(ParsedIntent {
            command: "rollback".into(),
            args: vec![app],
            confidence: 0.85,
        });
    }

    // Backup patterns
    if let Some(app) = extract_after(&lower, &["backup ", "backup the ", "snapshot "]) {
        return Some(ParsedIntent {
            command: "backup".into(),
            args: vec![app],
            confidence: 0.8,
        });
    }

    // Status patterns
    if matches!(
        lower.as_str(),
        "status"
            | "show status"
            | "fleet status"
            | "how are things"
            | "how's it going"
            | "what's up"
            | "everything ok"
            | "everything okay"
            | "are we up"
            | "system status"
    ) {
        return Some(ParsedIntent {
            command: "status".into(),
            args: vec![],
            confidence: 0.7,
        });
    }

    // Service patterns: "service status nginx", "restart nginx service".
    //
    // These are checked **before** the app-restart patterns: "restart
    // nginx service" names a *service*, not an app, and the app
    // pattern would otherwise swallow it.
    if let Some(kind) = extract_after(&lower, &["service status ", "status of the "]) {
        return Some(ParsedIntent {
            command: "service".into(),
            args: vec!["status".into(), strip_the(&kind)],
            confidence: 0.8,
        });
    }
    if let Some(kind) = extract_after(
        &lower,
        &[
            "service restart ",
            "restart the service ",
            "install service ",
            "install the service ",
        ],
    ) {
        let kind = strip_the(&kind)
            .trim_end_matches(" service")
            .trim()
            .to_string();
        let verb = if lower.starts_with("install") {
            "install"
        } else {
            "restart"
        };
        return Some(ParsedIntent {
            command: "service".into(),
            args: vec![verb.into(), kind],
            confidence: 0.8,
        });
    }
    if let Some(kind) = extract_after(&lower, &["install ", "install the "]) {
        return Some(ParsedIntent {
            command: "service".into(),
            args: vec!["install".into(), strip_the(&kind)],
            confidence: 0.7,
        });
    }
    // "restart nginx service" / "install nginx service" — the
    // service kind sits *between* the verb and the word "service",
    // so a prefix pattern cannot match it.
    if let Some(rest) = lower.strip_suffix(" service") {
        let rest = rest.trim();
        let (verb, kind) = match rest.strip_prefix("install ") {
            Some(k) => ("install", k.trim()),
            None => match rest.strip_prefix("restart ") {
                Some(k) => ("restart", k.trim()),
                None => ("restart", rest),
            },
        };
        if !kind.is_empty() && !kind.contains(' ') {
            return Some(ParsedIntent {
                command: "service".into(),
                args: vec![verb.into(), kind.to_string()],
                confidence: 0.8,
            });
        }
    }

    // App-restart patterns: "restart myapp", "restart the api app".
    //
    // Checked *after* the deploy/rollback/backup patterns so
    // "restart" never shadows a deployment command, and *after* the
    // service patterns so "restart nginx service" is a service.
    if let Some(app) = extract_after(
        &lower,
        &["restart app ", "restart the app ", "restart ", "bounce "],
    ) {
        let app = strip_the(&app).trim_end_matches(" app").trim().to_string();
        if !app.is_empty() && !app.ends_with(" service") {
            return Some(ParsedIntent {
                command: "app".into(),
                args: vec!["restart".into(), app],
                confidence: 0.8,
            });
        }
    }

    // phpMyAdmin patterns: "phpmyadmin link myapp", "link phpmyadmin for myapp".
    if let Some(app) = extract_after(
        &lower,
        &[
            "phpmyadmin link ",
            "link phpmyadmin for ",
            "phpmyadmin for ",
        ],
    ) {
        return Some(ParsedIntent {
            command: "phpmyadmin".into(),
            args: vec!["link".into(), app],
            confidence: 0.8,
        });
    }

    // Certificate patterns: "le issue example.com", "issue a certificate for example.com".
    if let Some(domain) = extract_after(
        &lower,
        &[
            "le issue ",
            "issue certificate for ",
            "issue a certificate for ",
            "certificate for ",
        ],
    ) {
        return Some(ParsedIntent {
            command: "le".into(),
            args: vec!["issue".into(), domain],
            confidence: 0.8,
        });
    }

    // Apps patterns
    if matches!(
        lower.as_str(),
        "list apps" | "show apps" | "my apps" | "what apps" | "which apps" | "app list"
    ) {
        return Some(ParsedIntent {
            command: "apps".into(),
            args: vec![],
            confidence: 0.7,
        });
    }

    // Doctor patterns
    if matches!(
        lower.as_str(),
        "doctor" | "run doctor" | "health check" | "check health" | "diagnostics" | "check system"
    ) {
        return Some(ParsedIntent {
            command: "doctor".into(),
            args: vec![],
            confidence: 0.6,
        });
    }

    // Deployments patterns
    if let Some(app) = extract_after(&lower, &["deployments ", "deployment history ", "history "]) {
        return Some(ParsedIntent {
            command: "deployments".into(),
            args: vec![app],
            confidence: 0.75,
        });
    }

    // Help patterns
    if matches!(
        lower.as_str(),
        "help" | "commands" | "what can you do" | "menu" | "options" | "?"
    ) {
        return Some(ParsedIntent {
            command: "help".into(),
            args: vec![],
            confidence: 0.5,
        });
    }

    // Secret patterns
    if let Some(rest) = lower.strip_prefix("secret ") {
        if let Some(app) = extract_after(rest, &["list ", "keys "]) {
            return Some(ParsedIntent {
                command: "secret".into(),
                args: vec!["list".into(), app],
                confidence: 0.7,
            });
        }
    }

    None
}

/// Extract the text after one of the given prefixes.
fn extract_after(text: &str, prefixes: &[&str]) -> Option<String> {
    for prefix in prefixes {
        if let Some(rest) = text.strip_prefix(prefix) {
            let rest = rest.trim().to_string();
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

/// Strip a leading "the " from a subject.
///
/// "restart the api app" names the app `api`, not `the api app`.
fn strip_the(subject: &str) -> String {
    let s = subject.trim();
    s.strip_prefix("the ").unwrap_or(s).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_intent() {
        let intent = parse_intent("deploy myapp").unwrap();
        assert_eq!(intent.command, "deploy");
        assert_eq!(intent.args, vec!["myapp"]);
        assert!(intent.confidence > 0.8);
    }

    #[test]
    fn deploy_with_the() {
        let intent = parse_intent("deploy the api service").unwrap();
        assert_eq!(intent.command, "deploy");
        assert_eq!(intent.args, vec!["the api service"]);
    }

    #[test]
    fn rollback_intent() {
        let intent = parse_intent("rollback myapp").unwrap();
        assert_eq!(intent.command, "rollback");
        assert_eq!(intent.args, vec!["myapp"]);
    }

    #[test]
    fn revert_intent() {
        let intent = parse_intent("revert the api").unwrap();
        assert_eq!(intent.command, "rollback");
        assert_eq!(intent.args, vec!["the api"]);
    }

    #[test]
    fn backup_intent() {
        let intent = parse_intent("backup myapp").unwrap();
        assert_eq!(intent.command, "backup");
        assert_eq!(intent.args, vec!["myapp"]);
    }

    #[test]
    fn status_intent_variants() {
        for input in &[
            "status",
            "show status",
            "how are things",
            "everything ok",
            "are we up",
        ] {
            let intent = parse_intent(input).unwrap();
            assert_eq!(intent.command, "status", "failed for: {input}");
        }
    }

    #[test]
    fn apps_intent() {
        let intent = parse_intent("list apps").unwrap();
        assert_eq!(intent.command, "apps");
    }

    #[test]
    fn doctor_intent() {
        let intent = parse_intent("health check").unwrap();
        assert_eq!(intent.command, "doctor");
    }

    #[test]
    fn help_intent() {
        let intent = parse_intent("what can you do").unwrap();
        assert_eq!(intent.command, "help");
    }

    #[test]
    fn deployments_intent() {
        let intent = parse_intent("deployments myapp").unwrap();
        assert_eq!(intent.command, "deployments");
        assert_eq!(intent.args, vec!["myapp"]);
    }

    #[test]
    fn secret_list_intent() {
        let intent = parse_intent("secret list myapp").unwrap();
        assert_eq!(intent.command, "secret");
        assert_eq!(intent.args, vec!["list", "myapp"]);
    }

    /// The host commands must be reachable by natural language too,
    /// or the bot is only usable by people who know the exact
    /// syntax.
    #[test]
    fn app_restart_intent() {
        let intent = parse_intent("restart myapp").expect("parses");
        assert_eq!(intent.command, "app");
        assert_eq!(intent.args, vec!["restart", "myapp"]);
    }

    #[test]
    fn app_restart_intent_strips_a_trailing_app() {
        let intent = parse_intent("restart the api app").expect("parses");
        assert_eq!(intent.command, "app");
        assert_eq!(intent.args, vec!["restart", "api"]);
    }

    #[test]
    fn service_status_intent() {
        let intent = parse_intent("service status nginx").expect("parses");
        assert_eq!(intent.command, "service");
        assert_eq!(intent.args, vec!["status", "nginx"]);
    }

    #[test]
    fn service_restart_intent() {
        let intent = parse_intent("restart nginx service").expect("parses");
        assert_eq!(intent.command, "service");
        assert_eq!(intent.args, vec!["restart", "nginx"]);
    }

    #[test]
    fn phpmyadmin_link_intent() {
        let intent = parse_intent("link phpmyadmin for myapp").expect("parses");
        assert_eq!(intent.command, "phpmyadmin");
        assert_eq!(intent.args, vec!["link", "myapp"]);
    }

    #[test]
    fn le_issue_intent() {
        let intent = parse_intent("issue a certificate for example.com").expect("parses");
        assert_eq!(intent.command, "le");
        assert_eq!(intent.args, vec!["issue", "example.com"]);
    }

    /// A restart must never shadow a deploy: "restart" and "deploy"
    /// are different verbs and the operator's intent matters.
    #[test]
    fn a_deploy_intent_is_not_turned_into_a_restart() {
        let intent = parse_intent("deploy myapp").expect("parses");
        assert_eq!(intent.command, "deploy");
    }

    #[test]
    fn gibberish_returns_none() {
        assert!(parse_intent("asdfghjkl").is_none());
        assert!(parse_intent("the quick brown fox").is_none());
    }

    #[test]
    fn case_insensitive() {
        let intent = parse_intent("DEPLOY MyApp").unwrap();
        assert_eq!(intent.command, "deploy");
        assert_eq!(intent.args, vec!["myapp"]);
    }

    #[test]
    fn ship_is_deploy_synonym() {
        let intent = parse_intent("ship myapp").unwrap();
        assert_eq!(intent.command, "deploy");
    }

    #[test]
    fn snapshot_is_backup_synonym() {
        let intent = parse_intent("snapshot myapp").unwrap();
        assert_eq!(intent.command, "backup");
    }
}
