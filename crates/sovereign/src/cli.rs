// F2: The CLI surface — top-level struct, subcommand tree, global flags.
// Per docs/phase-00-mvp.md §F2 (the 8 sub-tasks) and
// docs/product-ux.md §2 (the 8 CLI non-negotiables).
//
// The CLI is the product. This module is the single source of truth for every
// flag, subcommand, and help string the operator sees. The clap derive macros
// generate the help text, the shell completions, the man pages, and the
// OpenAPI spec from this one definition.

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

/// The top-level CLI. The global flags are available on every subcommand.
#[derive(Parser, Debug)]
#[command(
    name = "sovereign",
    version,
    about = "Sovereign Application Runtime — single-binary, self-hosted deployment runtime",
    long_about = "Run your own cloud. Single binary. No DevOps team.\n\
                  Sovereign is a Rust deployment runtime that ships your apps \
                  on your VPS, your hardware, or your air-gapped network. \
                  It is one binary, one SQLite file, and one CLI.",
    after_long_help = "\
QUICKSTART:
  sovereign init                       # detect your framework, write app.yaml
  sovereign login                      # open the browser, sign in to the control plane
  sovereign deploy                     # build, ship, get a live URL
  sovereign logs --app <APP> --follow  # tail the logs of a running app
  sovereign status                     # see your fleet at a glance
  sovereign doctor                     # diagnose the host (the on-call's first command)

MORE:
  sovereign rollback --app <APP> --list    # see all deploys of an app
  sovereign secret set DATABASE_URL --app <APP>   # set a secret (reads value from stdin)
  sovereign backup create --app postgres   # snapshot the database
  sovereign backup list                    # see all backups
  sovereign completions bash > /etc/bash_completion.d/sovereign   # install completions
  sovereign man /usr/local/share/man/man1/   # install man pages

DOCS:
  https://sovereignruntime.dev/docs/
  Per docs/phase-00-mvp.md §F2 (the 8 non-negotiables) and §F3+ for each subcommand."
)]
pub struct Cli {
    /// Control plane URL (env: SOVEREIGN_URL, default: http://127.0.0.1:7878)
    #[arg(
        long,
        env = "SOVEREIGN_URL",
        global = true,
        default_value = "http://127.0.0.1:7878"
    )]
    pub url: String,

    /// API token (env: SOVEREIGN_TOKEN)
    #[arg(long, env = "SOVEREIGN_TOKEN", global = true, hide_env_values = true)]
    pub token: Option<String>,

    /// Output format (auto-detected: text on TTY, JSON on a pipe)
    #[arg(long, value_enum, global = true, default_value_t = Format::Auto)]
    pub format: Format,

    /// Disable colored output (also: NO_COLOR=1)
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Show what would be done, but do not do it
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Verbosity (repeat for more: -v, -vv, -vvv)
    #[arg(long, short = 'v', global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

// Re-export the Output enum from the output module so clap can see it.
pub use crate::output::Format;

/// The subcommand tree. V0 ships the 10 subcommands in the F2 spec;
/// V1+ will add the rest (init's framework scan, tui, doctor, sovereignty-test, etc.).
#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Initialize a new app in the current directory
    Init {
        /// Framework to detect (auto-detect by default)
        #[arg(long, value_enum, default_value_t = Framework::Auto)]
        framework: Framework,
        /// Overwrite an existing `app.yaml` without prompting
        #[arg(long)]
        force: bool,
        /// Path to write `app.yaml` (defaults to `./app.yaml`)
        #[arg(long, default_value = "app.yaml")]
        output: std::path::PathBuf,
        /// App name (defaults to the current directory name)
        #[arg(long)]
        name: Option<String>,
        /// Print the framework registry (all supported frameworks
        /// with their default port, health_path, and run command)
        /// and exit. Does not scan the current directory.
        #[arg(long)]
        print_frameworks: bool,
    },

    /// Manage registered apps
    App {
        #[command(subcommand)]
        cmd: AppCmd,
    },

    /// Log in to the control plane (V0: generates / unlocks the local
    /// age master key; real OIDC is V2). Reads the passphrase from
    /// `SOVEREIGN_PASSPHRASE` or stdin.
    Login {
        /// Skip the interactive prompt; require `SOVEREIGN_PASSPHRASE`
        /// to be set. Useful for CI / scripted `init` flows.
        #[arg(long)]
        no_input: bool,
        /// Master-key path override (defaults to
        /// `/var/lib/sovereign/master.key` on Linux, the
        /// `directorie data` dir on macOS, `%APPDATA%\sovereign\`
        /// on Windows)
        #[arg(long)]
        master_key: Option<std::path::PathBuf>,
        /// Migrate an existing V0.1.0 bare-Bech32 master key
        /// to the V0.5 Argon2id-wrapped format and re-encrypt
        /// every secret under the new identity. Requires
        /// `SOVEREIGN_PASSPHRASE` (the new passphrase).
        #[arg(long)]
        migrate: bool,
    },

    /// Manage on-host image builds
    Build {
        #[command(subcommand)]
        cmd: crate::commands_build::BuildCommands,
    },

    /// Deploy an app
    Deploy {
        /// App to deploy (defaults to the app in the current directory)
        #[arg(long)]
        app: Option<String>,
        /// Image to deploy (overrides the app.yaml). For native mode,
        /// this is the path to the .sov archive.
        #[arg(long)]
        image: Option<String>,
        /// Deployment strategy
        #[arg(long, value_enum, default_value_t = Strategy::BlueGreen)]
        strategy: Strategy,
        /// Wait for the deploy to be healthy before exiting
        #[arg(long)]
        wait: bool,
        /// Stream deployment progress steps until settlement
        #[arg(long, conflicts_with = "wait")]
        watch: bool,
        /// Don't write `sovereign.lock` in the repo (F5 sub-task 5)
        #[arg(long)]
        no_lock: bool,
        /// (Native mode) Binary path inside the .sov archive
        #[arg(long)]
        native_binary: Option<String>,
        /// (Native mode) Exec start template (e.g. "./myapp --port {port}")
        #[arg(long)]
        native_exec_start: Option<String>,
        /// Target fleet server hostname (Phase 11.4)
        #[arg(long)]
        server: Option<String>,
        /// Permit policy WARN results for this deployment; the override is audited
        #[arg(long)]
        policy_warn_allow: bool,
    },

    /// Roll back an app to a previous deployment
    Rollback {
        /// App to roll back
        app: String,
        /// Deployment ID to roll back to (defaults to the previous successful deploy)
        #[arg(long)]
        to: Option<String>,
        /// List all deployments of the app
        #[arg(long)]
        list: bool,
        /// Max deployments to show in --list
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Why this rollback is happening. Recorded on the job and copied
        /// into the marker row's audit payload — a rollback that does not
        /// say why cannot be defended afterwards.
        #[arg(long, value_name = "REASON")]
        reason: Option<String>,
        /// Wait for the rollback job to settle, then report its outcome.
        /// Without this the command answers as soon as the intent is
        /// queued, which is the durable answer: the job row is the record.
        #[arg(long)]
        wait: bool,
    },

    /// Stream logs from a running app
    Logs {
        /// App to stream logs from
        app: String,
        /// Number of lines to show before following
        #[arg(long, default_value_t = 100)]
        tail: usize,
        /// Follow the log stream (Ctrl+C to exit)
        #[arg(long, short = 'f')]
        follow: bool,
        /// Show logs since timestamp or duration
        #[arg(long)]
        since: Option<String>,
        /// Filter log lines by substring (applied after secret redaction)
        #[arg(long)]
        grep: Option<String>,
        /// Emit one JSON object per line
        #[arg(long)]
        json: bool,
        /// Include timestamps in log lines
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        timestamps: bool,
        /// Suppress timestamps (overrides --timestamps)
        #[arg(long)]
        no_timestamps: bool,
    },

    /// Execute a non-interactive command inside a running app container
    Exec {
        /// App to execute command in
        app: String,
        /// Timeout in seconds (default 30s, max 300s)
        #[arg(long, default_value_t = 30)]
        timeout: u32,
        /// Output execution result as JSON
        #[arg(long)]
        json: bool,
        /// Command and arguments to run inside container
        #[arg(last = true)]
        argv: Vec<String>,
    },

    /// Show app status
    Status {
        /// App to show (defaults to all apps)
        #[arg(long)]
        app: Option<String>,
    },

    /// Inspect the durable deployment history (state machine + outcomes)
    ///
    /// Every change an app's deployment rows go through is recorded
    /// here — including auto-rollback swaps and startup-recovery
    /// closures — so "what happened to this app" never depends on
    /// who was around when it happened.
    Deployment {
        #[command(subcommand)]
        cmd: DeploymentCmd,
    },

    /// Manage git repository source and auto-pull tracking
    Source {
        #[command(subcommand)]
        cmd: SourceCmd,
    },

    /// Inspect and steer the orchestrator's durable work
    ///
    /// Nothing in the system executes an effect without a `job` row first,
    /// so this is where "did my deploy start?", "why is that webhook job
    /// parked?" and "stop that" get answered — from the row, not from a
    /// log file. `status` and `list` are pure reads; `cancel`, `approve`,
    /// `resume` and `close` are the operator half of the job state machine.
    Job {
        #[command(subcommand)]
        cmd: JobCmd,
    },

    /// Manage hostname -> app routing (F6). On `add`, a Caddy route
    /// is pushed to the admin API so the hostname serves the app.
    Domain {
        #[command(subcommand)]
        cmd: DomainCmd,
    },

    /// Manage secrets (zero-disk injection; values never touch the box)
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
    },

    /// Manage backups (snapshot, verify, restore, list)
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },

    /// Run the diagnostic checks (F9). The V0 binary ships the
    /// `basic` level only; higher levels return a clear "V1+"
    /// error so the operator knows what to upgrade to.
    Doctor {
        /// Diagnostic level (V0 supports `basic` only)
        #[arg(long, value_enum, default_value_t = DoctorLevelArg::Basic)]
        level: DoctorLevelArg,
        /// Print a longer description for every check, not just the
        /// short status glyph.
        #[arg(long)]
        explain: bool,
        /// Run any available auto-fix for failing checks (basic only)
        #[arg(long)]
        fix: bool,
        /// Write a markdown report to the given path (default:
        /// `/var/log/sovereign/doctor-<timestamp>.md` on Linux)
        #[arg(long)]
        report: Option<std::path::PathBuf>,
        /// Emit the full report as JSON on stdout
        #[arg(long)]
        json: bool,
    },

    /// Manage self-updates (F10). The V0 binary supports
    /// `check`, `apply`, `rollback`, and `history` against a
    /// release manifest endpoint.
    Update {
        #[command(subcommand)]
        cmd: UpdateCmd,
    },

    /// Generate shell completions (bash, zsh, fish, nushell, powershell)
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },

    /// Validate an `app.yaml` against the V0 schema. Useful for
    /// catching typos (`prot` instead of `port`, `Dockerfile`
    /// instead of `image`, etc.) before `sovereign deploy`.
    Validate {
        /// Path to the app.yaml to validate (defaults to `./app.yaml`).
        /// Pass `-` to read the YAML from stdin (CI hook).
        #[arg(default_value = "app.yaml")]
        path: std::path::PathBuf,
    },

    /// Manage system services (V0.6). Install, remove, check status,
    /// and restart managed services (nginx, mysql, mariadb, redis,
    /// vsftpd, letsencrypt, phpmyadmin).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },

    /// Start or manage the long-running daemon process. The daemon
    /// runs the HTTP server (webhooks, health, metrics) and the
    /// Telegram poller as a single systemd service.
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },

    /// Manage Telegram chatops (bot binding, poller lifecycle)
    Chatops {
        #[command(subcommand)]
        cmd: ChatopsCmd,
    },

    /// Manage users (add, list, disable, enable, unlock, whoami)
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },

    /// Manage API tokens (create, list, revoke)
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },

    /// Manage notification channels (alert routing for deploys,
    /// backups, doctor failures, and chatops events)
    Notify {
        #[command(subcommand)]
        cmd: NotifyCmd,
    },

    /// Generate the man page (writes sovereign.1 to the given directory)
    Man {
        /// Output directory (must exist)
        dir: String,
    },

    /// Print the version
    Version,

    /// Manage a per-user phpMyAdmin vhost (V0.6). Lets a tenant reach
    /// their database without a shell.
    Phpmyadmin {
        #[command(subcommand)]
        cmd: PhpmyadminCmd,
    },

    /// Manage per-app FTP jails (V0.6). Each (user, app) pair gets
    /// its own chrooted jail and a one-time password.
    Ftp {
        #[command(subcommand)]
        cmd: FtpCmd,
    },

    /// V1.0: manage servers in the multi-server fleet
    Server {
        #[command(subcommand)]
        cmd: ServerCmd,
    },

    /// V1.0: manage cloud providers
    Cloud {
        #[command(subcommand)]
        cmd: CloudCmd,
    },

    /// V1.0: open the localhost web UI in the default browser
    Ui {
        #[arg(long, default_value_t = 7879)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },

    /// V1.0: launch the ratatui dashboard
    Tui {
        #[arg(long, default_value_t = 500)]
        refresh_ms: u64,
    },

    /// V1.0: agent role (enroll + start)
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },

    /// V1.0: auto-optimize an app from observed metrics
    Optimize {
        #[arg(long)]
        app: String,
        #[arg(long)]
        apply: bool,
    },

    /// V1.0: performance benchmarks
    Bench {
        #[command(subcommand)]
        cmd: BenchCmd,
    },

    /// Inspect and safely compact the local SQLite database (Phase 20)
    Db {
        #[command(subcommand)]
        cmd: DbCmd,
    },

    /// Read or export the append-only audit ledger (Phase 20)
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },

    /// Manage ephemeral preview environments (Phase 15)
    Preview {
        #[command(subcommand)]
        cmd: PreviewCmd,
    },

    /// Run the inner dev loop with auto-restart on file change (Phase 14)
    Dev {
        /// Port override
        #[arg(long)]
        port: Option<u16>,
        /// Do not load secrets into dev environment
        #[arg(long)]
        no_secrets: bool,
        /// Do not run build steps
        #[arg(long)]
        no_build: bool,
        /// Do not watch for file changes
        #[arg(long)]
        no_watch: bool,
        /// Override start command
        #[arg(long)]
        cmd: Option<String>,
        /// Trailing args passed to dev process
        #[arg(last = true)]
        args: Vec<String>,
    },

    /// Diagnose and remediate a failed deployment or job (Phase 14)
    Explain {
        /// Deployment ID or Job ID to explain
        id: String,
        /// Output full structured FailureReport in JSON
        #[arg(long)]
        json: bool,
    },

    /// Model Context Protocol (MCP) server
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },

    /// Disaster recovery whole-host export and import (.sovdr)
    Dr {
        #[command(subcommand)]
        cmd: DrCmd,
    },

    /// Inspect the three-node rqlite high-availability control plane (Phase 21)
    Ha {
        #[command(subcommand)]
        cmd: HaCmd,
    },

    /// Inspect, install and enforce Rego policy packs (Phase 23)
    Policy {
        #[command(subcommand)]
        cmd: RegoPolicyCmd,
    },
}


#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum RegoPolicyCmd {
    /// Evaluate installed policy packs against an app's current deployment facts
    Check {
        #[arg(long)] app: String,
        #[arg(long, default_value = "prod")] env: String,
    },
    /// Validate and install a custom Rego pack in data.sovereign.custom.<id>
    Install {
        path: std::path::PathBuf,
        #[arg(long)] id: Option<String>,
    },
    /// List builtin and custom installed packs
    List,
    /// Enable an installed policy pack
    Enable { pack: String },
    /// Disable an installed policy pack (baseline is mandatory)
    Disable { pack: String },
    /// List the four builtin database migration-safety templates
    Templates,
    /// Evaluate and audit a bucket configuration change before provider mutation
    CheckBucket {
        #[arg(long)] app: String,
        #[arg(long, default_value = "prod")] env: String,
        #[arg(long)] bucket: String,
        #[arg(long, default_value = "private")] acl: String,
    },
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum McpCmd {
    /// Serve MCP over stdio
    Serve {
        /// Serve over stdio
        #[arg(long)]
        stdio: bool,
        /// Allow mutations through MCP tool calls
        #[arg(long)]
        allow_mutations: bool,
        /// Effective actor string (default: operator)
        #[arg(long)]
        actor: Option<String>,
    },
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum HaCmd {
    /// Read the cluster membership and voting quorum without changing it
    Status,
    /// List lifecycle journal operations that require reconciliation
    PendingOperations { #[arg(long)] journal_dir: std::path::PathBuf },
    /// Reconcile a membership operation from a fresh topology read; never retries the mutation
    ReconcileOperation { #[arg(long)] operation_id: uuid::Uuid, #[arg(long)] journal_dir: std::path::PathBuf },
    /// Provision one node from a validated three-voter JSON inventory
    ProvisionInitial {
        #[arg(long)] inventory: std::path::PathBuf,
        #[arg(long)] node_id: String,
        #[arg(long)] data_dir: std::path::PathBuf,
        #[arg(long)] environment_file: std::path::PathBuf,
        /// Must exactly equal `PROVISION <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Provision a replacement as a non-voting read replica with an explicit join list
    ProvisionReplacement {
        #[arg(long)] spec: std::path::PathBuf,
        #[arg(long, required = true, num_args = 3)] existing_raft: Vec<String>,
        #[arg(long = "existing-failure-domain", required = true, num_args = 3)] existing_failure_domains: Vec<String>,
        #[arg(long)] data_dir: std::path::PathBuf,
        #[arg(long)] environment_file: std::path::PathBuf,
        /// Must exactly equal `PROVISION-REPLACEMENT <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Persist a non-voting read-replica join intent before starting its service
    JoinReadReplicaIntent {
        #[arg(long)] spec: std::path::PathBuf,
        #[arg(long = "existing-failure-domain", required = true, num_args = 3)] existing_failure_domains: Vec<String>,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `JOIN-READ-REPLICA <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Verify a read-replica join before any voter promotion
    VerifyReadReplicaJoin {
        #[arg(long)] spec: std::path::PathBuf,
        #[arg(long)] operation_id: uuid::Uuid,
        #[arg(long)] journal_dir: std::path::PathBuf,
    },
    /// Promote a healthy verified read replica into the temporary fourth voter
    PromoteReadReplica {
        #[arg(long)] node_id: String,
        /// HTTPS API origin for the replacement node (must match the advertised host:port)
        #[arg(long)] replica_https_origin: String,
        #[arg(long)] verified_join_operation_id: uuid::Uuid,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `PROMOTE <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Demote an old non-leader voter after a verified replacement promotion
    DemoteVoter {
        #[arg(long)] node_id: String,
        #[arg(long)] verified_promotion_operation_id: uuid::Uuid,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `DEMOTE <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Record an operator attestation after stopping/draining a demoted node
    AttestDrain {
        #[arg(long)] node_id: String,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `DRAINED <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Remove a drained non-voting node using its verified drain attestation
    RemoveDrainedNode {
        #[arg(long)] node_id: String,
        #[arg(long)] drain_attestation_id: uuid::Uuid,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `REMOVE <node-id>`
        #[arg(long)] confirm: String,
    },
    /// Install the idempotency receipt and distributed fencing schemas
    InstallDataSchema {
        /// Must exactly equal `INSTALL HA DATA SCHEMA`
        #[arg(long)] confirm: String,
    },
    /// Prepare and publish an offline SQLite migration snapshot
    PrepareMigration {
        #[arg(long)] source_db: std::path::PathBuf,
        #[arg(long)] snapshot_dir: std::path::PathBuf,
        #[arg(long)] expected_schema_version: i64,
        /// Evidence that all local and remote writers are frozen
        #[arg(long)] freeze_attestation: String,
    },
    /// Inspect the durable HA migration freeze marker for a source SQLite database
    InspectMigrationFreeze {
        #[arg(long)] source_db: std::path::PathBuf,
    },
    /// Explicitly thaw SQLite writers after an abandoned/rolled-back cutover
    ThawMigration {
        #[arg(long)] source_db: std::path::PathBuf,
        #[arg(long)] freeze_id: uuid::Uuid,
        #[arg(long)] actor: String,
        #[arg(long)] reason: String,
        /// Must exactly equal `THAW SQLITE WRITERS`
        #[arg(long)] confirm: String,
    },
    /// Boot a verified migration snapshot into an isolated single-node cluster
    BootMigration {
        #[arg(long)] snapshot_dir: std::path::PathBuf,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `BOOT ISOLATED HA NODE`
        #[arg(long)] confirm: String,
    },
    /// Create an encrypted .sovdr bundle from the live rqlite backup API
    BackupCreate {
        #[arg(long)] destination: std::path::PathBuf,
        #[arg(long)] source_cluster: String,
        #[arg(long, default_value_t = 8 * 1024 * 1024 * 1024u64)] max_bytes: u64,
    },
    /// Restore an encrypted HA backup into an isolated single-node cluster
    BackupRestore {
        #[arg(long)] bundle: std::path::PathBuf,
        #[arg(long)] actor: String,
        #[arg(long)] journal_dir: std::path::PathBuf,
        /// Must exactly equal `RESTORE ISOLATED HA NODE`
        #[arg(long)] confirm: String,
    },
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum DrCmd {
    /// Export whole-host state, keys, and configurations into a .sovdr bundle
    Export {
        /// Output .sovdr file path
        #[arg(long, short = 'o')]
        out: Option<std::path::PathBuf>,
        /// Explicit SQLite DB path override
        #[arg(long)]
        db: Option<std::path::PathBuf>,
        /// Explicit master key path override
        #[arg(long)]
        master_key_path: Option<std::path::PathBuf>,
        /// Daemon config file path
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Backups directory
        #[arg(long)]
        backup_dir: Option<std::path::PathBuf>,
        /// Include daemon configuration in bundle
        #[arg(long)]
        include_config: bool,
        /// Include sink backup snapshots in bundle
        #[arg(long)]
        include_backups: bool,
        /// Include declared volume mounts in bundle
        #[arg(long)]
        include_volumes: bool,
        /// Allow exporting while daemon is running
        #[arg(long)]
        allow_live: bool,
        /// Export bundle without master key
        #[arg(long)]
        no_key: bool,
    },
    /// Inspect a .sovdr bundle without extracting
    Inspect {
        /// Bundle file path to inspect
        file: std::path::PathBuf,
    },
    /// Import a .sovdr bundle into a fresh host
    Import {
        /// Bundle file path to import
        file: std::path::PathBuf,
        /// Target database path override
        #[arg(long)]
        db: Option<std::path::PathBuf>,
        /// Target master key path override
        #[arg(long)]
        master_key_path: Option<std::path::PathBuf>,
        /// Target config directory override (default /etc/sovereign/)
        #[arg(long)]
        config_root: Option<std::path::PathBuf>,
        /// Target backup sink directory override
        #[arg(long)]
        backup_dir: Option<std::path::PathBuf>,
        /// Root beneath which declared application volumes are restored
        #[arg(long)]
        volumes_root: Option<std::path::PathBuf>,
        /// Force overwrite configuration files if present
        #[arg(long)]
        force_config: bool,
        /// Force replace destination volume directories if present
        #[arg(long)]
        force_volumes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum AppCmd {
    /// Register an app with the local control plane
    Create {
        /// App name (defaults to `app.yaml`'s name, then the
        /// current directory name)
        name: Option<String>,
        /// Target environment (dev, staging, prod)
        #[arg(long, default_value = "dev")]
        env: String,
        /// Owning principal (`system`, `user:<id>`, `team:<name>`)
        #[arg(long, default_value = "system")]
        owner: String,
    },
    /// Change an app's registration after creation
    ///
    /// The registered row is what the runtime reads — the webhook gate,
    /// deploy mode, and pinned image. `app.yaml` is left untouched; re-run
    /// `sovereign init --force` to regenerate it from the scaffold.
    Set {
        /// App name (as registered)
        name: String,
        #[command(flatten)]
        args: SetArgs,
    },
    /// View or update an app's isolation and runtime configuration
    Config {
        #[command(subcommand)]
        cmd: AppConfigCmd,
    },
    /// List registered apps
    List {
        /// Include preview apps (hidden by default)
        #[arg(long)]
        all: bool,
    },
}

/// Ephemeral preview environment subcommands (Phase 15).
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum PreviewCmd {
    /// Enable preview environments for an app
    Enable {
        /// Primary app name
        app: String,
        /// Domain suffix for generated preview hostnames (e.g. "preview.example.com")
        #[arg(long)]
        domain_suffix: String,
        /// Maximum concurrent live preview environments
        #[arg(long, default_value_t = 3)]
        max_live: u32,
        /// TTL in hours before automatic destruction
        #[arg(long, default_value_t = 72)]
        ttl_hours: u32,
        /// Copy primary app secrets to preview environments
        #[arg(long)]
        with_secrets: bool,
    },
    /// Disable preview environments for an app
    Disable {
        /// Primary app name
        app: String,
        /// Teardown all existing preview environments immediately
        #[arg(long)]
        destroy_now: bool,
    },
    /// Manually create a preview environment
    Create {
        /// Primary app name
        app: String,
        /// Git branch name
        #[arg(long)]
        branch: Option<String>,
        /// Git commit SHA
        #[arg(long)]
        commit: Option<String>,
        /// Custom hostname override
        #[arg(long)]
        hostname: Option<String>,
        /// Copy primary app secrets to preview environment
        #[arg(long)]
        with_secrets: bool,
        /// TTL in hours override
        #[arg(long)]
        ttl_hours: Option<u32>,
    },
    /// List preview environments
    List {
        /// Filter by primary app name
        #[arg(long)]
        app: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Destroy a preview environment by ID or branch name
    Destroy {
        /// Preview ID or branch name to destroy
        target: String,
        /// Primary app name (required if target is a branch)
        #[arg(long)]
        app: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum AppConfigCmd {
    /// Show an app's isolation and runtime configuration
    Show {
        /// App name (as registered)
        app: String,
    },
    /// Set an app's isolation and runtime configuration (requires redeployment)
    Set {
        /// App name (as registered)
        app: String,
        /// CPU quota (e.g. "1.5 cores", "500m")
        #[arg(long)]
        cpu: Option<String>,
        /// Memory hard cap (e.g. "64M", "512MiB", "1G")
        #[arg(long)]
        memory: Option<String>,
        /// Task/PID limit
        #[arg(long)]
        pids: Option<u32>,
        /// Network policy: isolated or egress
        #[arg(long)]
        network: Option<String>,
        /// Egress CIDR allowlist (comma-separated or multiple flags)
        #[arg(long, value_delimiter = ',')]
        egress_allow: Vec<String>,
        /// Port publishing policy: none or allowlist
        #[arg(long)]
        ports: Option<String>,
        /// Port allowlist (comma-separated or multiple flags)
        #[arg(long, value_delimiter = ',')]
        port_allowlist: Vec<u16>,
        /// User namespace mode: host or remap
        #[arg(long)]
        userns: Option<String>,
        /// Mount root filesystem as read-only
        #[arg(long)]
        read_only_root: Option<bool>,
    },
}

/// Flags accepted by `sovereign app set` (flattened into
/// [`AppCmd::Set`]). Every flag patches one column of the registered
/// row; `--unset` clears the nullable ones.
#[derive(Args, Debug)]
pub struct SetArgs {
    /// Enable (`true`) or disable (`false`) webhook auto-deploy
    #[arg(long, action = clap::ArgAction::Set)]
    pub auto_deploy: Option<bool>,
    /// Branch whose pushes trigger auto-deploy
    #[arg(long)]
    pub source_branch: Option<String>,
    /// Deploy mode: pull, build, pack, or native
    #[arg(long)]
    pub deploy_mode: Option<String>,
    /// Pinned container image for pull-mode deploys
    #[arg(long)]
    pub image_ref: Option<String>,
    /// Source repository for build-mode deploys
    #[arg(long)]
    pub source_repo: Option<String>,
    /// Auto-deploy window (`HH:MM-HH:MM UTC`, e.g. `09:00-17:00 UTC`)
    #[arg(long)]
    pub auto_deploy_window: Option<String>,
    /// Hourly cap on webhook auto-deploys (0 = unlimited)
    #[arg(long)]
    pub max_auto_deploys_per_hour: Option<u32>,
    /// Clear a nullable field (source_branch, source_repo, image_ref,
    /// auto_deploy_window); repeatable, wins over a set of the same field
    #[arg(long = "unset", value_name = "FIELD")]
    pub unset: Vec<String>,
}

/// Subcommands for `sovereign deployment` — the read-only surface over
/// the deployment workflow's durable record.
#[derive(Subcommand, Debug)]
pub enum DeploymentCmd {
    /// List an app's deployments, newest first
    History {
        /// App name (as registered)
        app: String,
        /// Max rows to show
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show one deployment in full
    Show {
        /// Deployment ID (as printed by `history` or `deploy`)
        id: String,
    },
}

/// Subcommands for `sovereign job` — the operator surface over the
/// orchestrator's durable work (plan §8.3).
#[derive(Subcommand, Debug)]
pub enum JobCmd {
    /// List jobs, newest first
    List {
        /// Only jobs in this state (`queued`, `running`, `needs_operator`, …)
        #[arg(long, value_name = "STATE")]
        state: Option<String>,
        /// Only jobs of this kind (`deploy`, `routes.reconcile`, …)
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Max rows to show
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show one job in full
    Status {
        /// Job ID (as printed by `list` or the submitting command)
        id: String,
        /// Also print the checkpoint document (it echoes the job's submitted
        /// parameters, which can carry a secret reference)
        #[arg(long)]
        verbose: bool,
    },
    /// Block until the job finishes, then report its outcome
    ///
    /// Exits 0 only on `succeeded`. A parked job ends the wait early with
    /// its state printed: waiting for a human is not a timeout.
    Wait {
        /// Job ID
        id: String,
        /// Seconds to wait before giving up (the job keeps running)
        #[arg(long, default_value_t = 600)]
        timeout: u32,
    },
    /// Ask a job to stop at its next step boundary
    ///
    /// A `queued` or `awaiting_approval` job is cancelled outright: nothing
    /// has started. A running one sets `cancel_requested`, and the worker
    /// honors it at its next checkpoint — a cancel cannot reach into an
    /// external call already in flight, which is why the job may still
    /// report `ambiguous` afterwards.
    Cancel {
        /// Job ID
        id: String,
    },
    /// Release a job that is waiting for approval so it may be claimed
    Approve {
        /// Job ID
        id: String,
    },
    /// Requeue a job that was parked for an operator
    Resume {
        /// Job ID
        id: String,
    },
    /// Close a parked job without running it
    Close {
        /// Job ID
        id: String,
    },
}

/// Subcommands for `sovereign source` — manage git repository source and auto-pull tracking
#[derive(Subcommand, Debug, Clone)]
pub enum SourceCmd {
    /// Attach or configure a git source for an app
    Add {
        /// App name or UUID
        app: String,
        /// Remote Git repository URL (https:// or git@)
        repo_url: String,
        /// Git ref to track (default: refs/heads/main)
        #[arg(long, default_value = "refs/heads/main")]
        git_ref: String,
        /// Secret name containing the deploy SSH key
        #[arg(long)]
        key_secret: Option<String>,
        /// Monorepo subdirectory root (e.g. services/api)
        #[arg(long)]
        subpath: Option<String>,
        /// Automatically trigger deploy on new commits
        #[arg(long)]
        auto_pull: bool,
        /// Polling interval in seconds (optional fallback)
        #[arg(long)]
        poll: Option<u32>,
        /// Allow force pushes to trigger redeploy
        #[arg(long)]
        force_push_redeploys: bool,
    },
    /// List configured git sources
    List {
        /// Filter by app name or UUID
        app: Option<String>,
    },
    /// Fetch remote ref and record observed commit (never deploys)
    Sync {
        /// App name or UUID
        app: String,
    },
    /// Detach git source from an app
    Remove {
        /// App name or UUID
        app: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServerCmd {
    Add {
        spec: String,
        #[arg(long)]
        wait: bool,
    },
    List,
    Drain {
        hostname: String,
    },
    Undrain {
        hostname: String,
    },
    Remove {
        hostname: String,
        #[arg(long)]
        destroy: bool,
    },
    Status {
        hostname: String,
    },
    /// Inspect the actual runtime state of one deployment on an enrolled worker.
    Inspect {
        hostname: String,
        /// UUID of the application.
        #[arg(long)]
        app_id: uuid::Uuid,
        /// UUID of the deployment; its original job must target this host.
        #[arg(long)]
        deployment_id: uuid::Uuid,
    },
    Logs {
        hostname: String,
        /// UUID of the application whose remote deployment logs are requested.
        #[arg(long)]
        app_id: uuid::Uuid,
        /// UUID of the deployment; it must have originated on this server.
        #[arg(long)]
        deployment_id: uuid::Uuid,
        #[arg(long, default_value_t = 50)]
        lines: u32,
    },
    /// Stop one verified remote deployment on an enrolled worker.
    Stop {
        hostname: String,
        /// UUID of the application.
        #[arg(long)]
        app_id: uuid::Uuid,
        /// UUID of the deployment; its original job must target this server.
        #[arg(long)]
        deployment_id: uuid::Uuid,
        /// Maximum graceful-stop timeout (1–300 seconds).
        #[arg(long, default_value_t = 30)]
        timeout_seconds: u64,
    },
    /// Print each host's version, channel, and whether it is behind (Phase 06.5)
    Versions,
}

#[derive(Subcommand, Debug)]
pub enum CloudCmd {
    Auth {
        #[command(subcommand)]
        cmd: CloudAuthCmd,
    },
    /// List supported cloud providers and their capabilities
    Providers,
    Ls {
        provider: String,
    },
    Create {
        provider: String,
        #[arg(long)]
        region: String,
        #[arg(long)]
        size: String,
        #[arg(long)]
        label: String,
    },
    Destroy {
        provider: String,
        vm_id: String,
    },
    Pricing {
        provider: String,
        #[arg(long)]
        region: String,
        #[arg(long)]
        size: String,
    },
    Regions {
        provider: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum CloudAuthCmd {
    Set {
        #[arg(long)]
        provider: String,
        #[arg(long, default_value = "")]
        account: String,
        #[arg(long)]
        token_file: Option<std::path::PathBuf>,
        #[arg(long, hide = true)]
        token: Option<String>,
    },
    Show {
        #[arg(long)]
        provider: String,
        #[arg(long, default_value = "")]
        account: String,
    },
    Clear {
        #[arg(long)]
        provider: String,
        #[arg(long, default_value = "")]
        account: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    Enroll {
        /// Control-plane origin (HTTPS required; loopback HTTP is for local tests only)
        #[arg(long)]
        url: String,
        /// Read the one-time enrollment token from a private 0600 file instead of prompting
        #[arg(long, value_name = "PATH")]
        token_file: Option<std::path::PathBuf>,
    },
    Start,
    Status,
    /// Stop accepting new commands after the current command finishes.
    Drain,
    /// Clear the local drain latch after the server has been undrained.
    Undrain,
}

#[derive(Subcommand, Debug)]
pub enum BenchCmd {
    Boot {
        #[arg(long, default_value_t = 50)]
        iterations: u32,
    },
}

#[derive(Subcommand, Debug)]
pub enum DbCmd {
    /// Report file size, SQLite page accounting, and largest tables
    Size {
        /// Force JSON output regardless of the global output format
        #[arg(long)]
        json: bool,
    },
    /// Reclaim free SQLite pages with a verified atomic replacement
    Compact {
        /// Acknowledge the offline whole-file rewrite
        #[arg(long, required = true)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum AuditCmd {
    /// Read the newest append-only audit records
    List {
        #[arg(long)]
        actor: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        target: Option<String>,
        /// RFC 3339 inclusive lower timestamp bound
        #[arg(long)]
        since: Option<String>,
        /// RFC 3339 exclusive upper timestamp bound
        #[arg(long)]
        until: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Stream the selected immutable audit range as JSON Lines
    Export {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        /// Output path; `-` writes to stdout. Existing files are never overwritten.
        #[arg(long, default_value = "-")]
        out: String,
    },
}

/// The framework to detect / generate. Auto-detects by reading package.json,
/// requirements.txt, go.mod, Gemfile, composer.json, mix.exs, etc.
#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Framework {
    #[default]
    Auto,
    Fastapi,
    Flask,
    Django,
    Nextjs,
    Nuxt,
    Sveltekit,
    Remix,
    Laravel,
    Go,
    Rails,
    Astro,
    Static,
    Express,
    Phoenix,
    Deno,
    Generic,
}

/// The deploy strategy. V0 ships BlueGreen; Rolling and Recreate are V1+.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Strategy {
    #[default]
    BlueGreen,
    Rolling,
    Recreate,
}

/// The supported shells for completion generation.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Nushell,
    Powershell,
}

/// The secret subcommand tree. F7 implements the actual store.
#[derive(Subcommand, Debug)]
pub enum SecretCmd {
    /// Set a secret (reads the value from stdin to avoid /proc/<pid>/cmdline leaks)
    Set {
        /// Secret key (e.g. DATABASE_URL)
        key: String,
        /// App the secret belongs to
        #[arg(long)]
        app: String,
    },
    /// List the secret keys for an app (values are NEVER shown)
    List {
        /// App to list secrets for
        app: String,
    },
    /// Rotate a secret (generates a new value, deploys a new revision)
    Rotate {
        /// Secret key to rotate
        key: String,
        /// App the secret belongs to
        #[arg(long)]
        app: String,
    },
}

/// The backup subcommand tree. F8 implements the actual snapshot logic.
#[derive(Subcommand, Debug)]
pub enum BackupCmd {
    /// Create a backup set (whole-state or app-scoped)
    Create {
        /// App to back up (if omitted, captures whole-state set)
        #[arg(long)]
        app: Option<String>,
    },
    /// List all backup sets
    List,
    /// Verify a backup set with a restore drill to scratch
    Verify {
        /// Backup ID to verify
        backup_id: String,
    },
    /// Restore a backup set with epoch guard
    Restore {
        /// Backup ID to restore
        backup_id: String,
        /// Destination path for restored files (if omitted, restores live)
        #[arg(long)]
        to: Option<String>,
        /// Force restore of an older data epoch
        #[arg(long)]
        force: bool,
        /// Required rationale when --force is used
        #[arg(long)]
        reason: Option<String>,
        /// Run restore as a durable orchestrator job
        #[arg(long)]
        as_job: bool,
    },
    /// Prune old backup sets according to a retention policy
    Prune {
        /// Keep only the N most recent backup sets
        #[arg(long)]
        keep_last: Option<u32>,
        /// Delete backup sets older than this timestamp (RFC 3339, e.g. "2024-01-15T00:00:00Z")
        #[arg(long)]
        older_than: Option<String>,
        /// Scope filter (state, app, dr)
        #[arg(long)]
        scope: Option<String>,
        /// Report which backup sets would be deleted without deleting them
        #[arg(long)]
        dry_run: bool,
    },
}

/// The service subcommand tree (V0.6). Install, remove, check status,
/// and restart managed system services.
#[derive(Subcommand, Clone, Debug)]
pub enum ServiceCmd {
    /// Install a system service (apt + systemd)
    Install {
        /// Service to install (nginx, mysql, mariadb, redis, vsftpd, letsencrypt, phpmyadmin)
        kind: String,
        /// Pinned version (e.g. "1.24.0-0ubuntu3"). If omitted, installs the latest.
        #[arg(long)]
        version: Option<String>,
        /// Skip `systemctl enable --now` after install
        #[arg(long)]
        no_start: bool,
    },
    /// Remove (purge) a system service
    Remove {
        /// Service to remove
        kind: String,
        /// Remove config files too (apt purge vs remove)
        #[arg(long)]
        purge: bool,
    },
    /// Check the status of a system service
    Status {
        /// Service to check (or "all" for every managed service)
        kind: String,
    },
    /// Restart a system service (systemctl restart)
    Restart {
        /// Service to restart
        kind: String,
    },
    /// Validate configuration for a system service (e.g. `nginx -t`)
    Validate {
        /// Service to validate
        kind: String,
    },
    /// List all managed system services with their current status
    List,
    /// Let's Encrypt: issue, renew, and manage the renewal timer
    Le {
        #[command(subcommand)]
        cmd: LeCmd,
    },
}

/// The Let's Encrypt subcommand tree (V0.6 §S2).
///
/// Caddy already does automatic TLS for the app fleet. These commands
/// are for the *system* servers — the operator's own nginx vhosts and
/// the phpMyAdmin vhost — which need real Let's Encrypt
/// certificates.
#[derive(Subcommand, Clone, Debug)]
pub enum LeCmd {
    /// Issue a certificate for a domain and install it into a service
    Issue {
        /// The domain to issue for (e.g. "pma.example.com")
        #[arg(long)]
        domain: String,
        /// The service to install the certificate into
        /// (nginx, phpmyadmin, caddy)
        #[arg(long, default_value = "nginx")]
        service: String,
        /// An extra domain for the same certificate (repeatable)
        #[arg(long = "alt-domain")]
        alt_domains: Vec<String>,
        /// Use the Let's Encrypt **staging** environment: untrusted
        /// certificates, but no rate limit. Rehearse here first.
        #[arg(long)]
        staging: bool,
        /// Prove the challenge over DNS-01 instead of HTTP-01. Needed
        /// for wildcard certificates, which HTTP-01 cannot issue.
        #[arg(long, value_name = "PROVIDER")]
        dns_provider: Option<String>,
        /// The ACME account email, for expiry notices
        #[arg(long)]
        email: Option<String>,
        /// The path to the Sovereign binary the renewal timer calls
        /// (default: the current executable)
        #[arg(long)]
        binary: Option<String>,
    },
    /// Renew certificates
    Renew {
        /// Renew only this domain
        #[arg(long)]
        domain: Option<String>,
        /// Renew every certificate certbot knows about
        #[arg(long)]
        all: bool,
        /// Rehearse the renewal without actually renewing
        #[arg(long)]
        dry_run: bool,
    },
    /// Manage the DNS-01 provider credentials
    #[command(subcommand)]
    Dns(DnsCmd),
    /// List the certificates certbot manages, with their expiry dates
    Certs,
    /// Show the renewal timer's status
    Timer,
    /// Remove the renewal timer
    UninstallTimer,
}

/// The DNS-01 provider commands.
#[derive(Subcommand, Clone, Debug)]
pub enum DnsCmd {
    /// Store the credentials for a DNS-01 provider
    Set {
        /// The provider (cloudflare, route53)
        #[arg(long)]
        provider: String,
        /// The API token. For Route 53 this is
        /// "access_key_id:secret_access_key".
        #[arg(long)]
        token: String,
    },
    /// Show which providers are configured
    List,
}

/// The daemon subcommand tree. Runs the long-lived HTTP server and
/// Telegram poller as a single process, managed by systemd.
#[derive(Subcommand, Debug)]
pub enum DaemonCmd {
    /// Start the daemon (blocks until SIGTERM/SIGINT)
    Start {
        /// Listen address override (default: 127.0.0.1:8443)
        #[arg(long)]
        listen: Option<String>,
        /// Path to sovereign.toml (default: $SOVEREIGN_CONFIG, else
        /// /etc/sovereign/sovereign.toml when present)
        #[arg(long, env = "SOVEREIGN_CONFIG", hide_env_values = true)]
        config: Option<String>,
    },
    /// Install the systemd unit file and enable the service
    Install {
        /// Override the unit name (default: sovereign-daemon)
        #[arg(long, default_value = "sovereign-daemon")]
        unit_name: String,
    },
    /// Show daemon status (is it running? uptime? version?)
    Status,
    /// Show recent daemon logs (journalctl -u sovereign-daemon -n 50)
    Logs {
        /// Number of lines to show
        #[arg(long, default_value_t = 50)]
        lines: u32,
    },
}

/// The chatops subcommand tree. Manages the Telegram bot binding
/// and poller lifecycle.
#[derive(Subcommand, Debug)]
pub enum ChatopsCmd {
    /// Generate a 6-digit binding code and print a deeplink.
    /// The operator shares the deeplink with the user; the user
    /// clicks it to send `/start <code>` to the bot.
    Init {
        /// Sovereign user email to bind
        #[arg(long)]
        user: String,
    },
    /// Start the Telegram long-polling loop (blocks).
    /// Requires SOVEREIGN_TELEGRAM_TOKEN env var or --token flag.
    Start {
        /// Telegram bot token (env: SOVEREIGN_TELEGRAM_TOKEN)
        #[arg(long, env = "SOVEREIGN_TELEGRAM_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Revoke a Telegram binding (unbind chat_id from user)
    Revoke {
        /// User email to unbind
        #[arg(long)]
        user: String,
    },
    /// List active Telegram bindings
    Bindings,
}

/// User management subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum UserCmd {
    /// Add a new user. The first user becomes the bootstrap owner.
    Add {
        /// Email address
        email: String,
        /// Password (reads from stdin if not provided)
        #[arg(long)]
        password: bool,
        /// SSO-only account (S3.7): no password is set; the
        /// provider-verified identity binds on first SSO login with
        /// this email. `<google|github>`. Mutually exclusive with
        /// `--password`.
        #[arg(long)]
        oidc: Option<String>,
        /// Role (default: viewer)
        #[arg(long, default_value = "viewer")]
        role: String,
        /// Display name
        #[arg(long)]
        name: Option<String>,
    },
    /// List all users
    List {
        /// Filter by role
        #[arg(long)]
        role: Option<String>,
    },
    /// Disable a user (soft-delete)
    Disable {
        /// Email of user to disable
        email: String,
    },
    /// Re-enable a disabled user
    Enable {
        /// Email of user to enable
        email: String,
    },
    /// Clear a login lockout (durable failed-login ledger)
    Unlock {
        /// Email of the locked-out account
        email: String,
    },
    /// Set or change a user's password (reads from stdin)
    SetPassword {
        /// Email of the user whose password will change
        email: String,
    },
    /// Show current user context
    Whoami,
}

/// The notification subcommand tree. `sovereign notify channel ...`
/// manages the alert-channel roster stored in the `notifier_channel`
/// table (migration 0014_notifier.sql).
#[derive(Subcommand, Debug, Clone)]
pub enum NotifyCmd {
    /// Manage notification channels
    Channel {
        #[command(subcommand)]
        cmd: NotifyChannelCmd,
    },
}

/// The channel subcommand tree.
#[derive(Subcommand, Debug, Clone)]
pub enum NotifyChannelCmd {
    /// Add a notification channel
    Add {
        /// Operator-readable label (e.g. "ops-slack")
        label: String,
        /// Channel kind
        #[arg(long, value_enum)]
        kind: ChannelKindArg,
        /// Channel-specific configuration as a JSON object
        /// (e.g. '{"url":"https://hooks.slack.com/..."}')
        #[arg(long)]
        config: String,
        /// Add the channel in a disabled state
        #[arg(long, default_value_t = false)]
        disabled: bool,
    },
    /// List every configured channel
    List,
    /// Disable a channel (keeps the row so the audit trail survives)
    Remove {
        /// Channel ID (UUID) to disable
        id: String,
    },
    /// Send a synthetic event through a channel to verify it works
    Test {
        /// Channel ID (UUID) to test
        id: String,
        /// Event title
        #[arg(long, default_value = "Sovereign test event")]
        title: String,
        /// Event body
        #[arg(long, default_value = "If you can read this, the channel works.")]
        body: String,
    },
}

/// The 10 alert channel kinds. Mirrors
/// `sovereign_core::ports::notifier::ChannelKind` but uses a local
/// `ValueEnum` so the CLI binary stays independent of the port's
/// clap surface.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKindArg {
    Log,
    Webhook,
    Slack,
    Discord,
    Telegram,
    Email,
    Pagerduty,
    Opsgenie,
    Signal,
    Ntfy,
}

impl ChannelKindArg {
    /// The stable string form written to the `notifier_channel.kind`
    /// column and printed by the CLI.
    pub fn as_str(self) -> &'static str {
        use sovereign_core::ports::notifier::ChannelKind;
        ChannelKind::from(self).as_str()
    }
}

impl From<ChannelKindArg> for sovereign_core::ports::notifier::ChannelKind {
    fn from(k: ChannelKindArg) -> Self {
        use sovereign_core::ports::notifier::ChannelKind;
        match k {
            ChannelKindArg::Log => ChannelKind::Log,
            ChannelKindArg::Webhook => ChannelKind::Webhook,
            ChannelKindArg::Slack => ChannelKind::Slack,
            ChannelKindArg::Discord => ChannelKind::Discord,
            ChannelKindArg::Telegram => ChannelKind::Telegram,
            ChannelKindArg::Email => ChannelKind::Email,
            ChannelKindArg::Pagerduty => ChannelKind::Pagerduty,
            ChannelKindArg::Opsgenie => ChannelKind::Opsgenie,
            ChannelKindArg::Signal => ChannelKind::Signal,
            ChannelKindArg::Ntfy => ChannelKind::Ntfy,
        }
    }
}

/// API token management subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum TokenCmd {
    /// Create a new API token
    Create {
        /// Token name
        name: String,
        /// Comma-separated scopes (e.g. "app.deploy,secret.read")
        #[arg(long)]
        scopes: String,
        /// TTL (e.g. "30d", "24h")
        #[arg(long)]
        ttl: Option<String>,
    },
    /// List API tokens
    List,
    /// Revoke an API token
    Revoke {
        /// Token name to revoke
        name: String,
    },
}

/// The phpMyAdmin subcommand tree (V0.6 §S5). Exposes a per-user
/// phpMyAdmin vhost so a tenant can reach their database without a
/// shell.
#[derive(Subcommand, Debug, Clone)]
pub enum PhpmyadminCmd {
    /// Create (or update) the per-user phpMyAdmin vhost for an app
    Link {
        /// The app the vhost is scoped to
        app: String,
        /// The sovereign user the vhost belongs to
        #[arg(long)]
        user: String,
        /// The hostname to serve the vhost on
        #[arg(long)]
        hostname: Option<String>,
        /// The database the vhost may reach (defaults to the app name)
        #[arg(long)]
        database: Option<String>,
    },
    /// Show whether phpMyAdmin is installed and a vhost is enabled
    Status,
    /// Remove the per-user phpMyAdmin vhost for an app
    Unlink {
        /// The app the vhost was scoped to
        app: String,
        /// The sovereign user the vhost belongs to
        #[arg(long)]
        user: String,
    },
}

/// The FTP subcommand tree (V0.6 §S5). Manages per-(user, app) FTP
/// jails with one-time passwords.
#[derive(Subcommand, Debug, Clone)]
pub enum FtpCmd {
    /// Create the jail for an app and issue a one-time password
    Grant {
        /// The app the jail serves
        app: String,
        /// The sovereign user the jail belongs to
        #[arg(long)]
        user: String,
        /// How long the password stays valid (default 24h)
        #[arg(long, default_value_t = 24)]
        ttl_hours: u64,
    },
    /// List the FTP jails
    List,
    /// Remove the jail for an app
    Revoke {
        /// The app the jail served
        app: String,
        /// The sovereign user the jail belonged to
        #[arg(long)]
        user: String,
    },
}

/// The diagnostic level argument for the CLI. Mirrors
/// `sovereign_doctor::DoctorLevel` but uses a local `ValueEnum`
/// so the CLI binary does not have to depend on the doctor crate's
/// clap feature surface.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorLevelArg {
    Basic,
    Standard,
    Full,
    Paranoid,
    Custom,
}

impl DoctorLevelArg {
    pub fn to_doctor_level(self) -> sovereign_doctor::DoctorLevel {
        match self {
            DoctorLevelArg::Basic => sovereign_doctor::DoctorLevel::Basic,
            DoctorLevelArg::Standard => sovereign_doctor::DoctorLevel::Standard,
            DoctorLevelArg::Full => sovereign_doctor::DoctorLevel::Full,
            DoctorLevelArg::Paranoid => sovereign_doctor::DoctorLevel::Paranoid,
            DoctorLevelArg::Custom => sovereign_doctor::DoctorLevel::Custom,
        }
    }
}

/// The domain subcommand tree (F6). V0 implements `add` and `list`;
/// `remove` and `inspect` (TLS state) are V1.
#[derive(Subcommand, Debug)]
pub enum DomainCmd {
    /// Add a hostname for an app (registered unverified; reconciler applies upon verification).
    Add {
        /// Hostname to add (e.g. `api.example.com`)
        hostname: String,
        /// App the hostname points to
        #[arg(long)]
        app: String,
        /// Optional route timeout in seconds (1..3600)
        #[arg(long)]
        timeout_secs: Option<u32>,
        /// Optional rate limit requests-per-second (1..100000)
        #[arg(long)]
        rate_limit_rps: Option<u32>,
        /// Optional rate limit burst size
        #[arg(long)]
        rate_limit_burst: Option<u32>,
    },
    /// List hostnames registered for an app
    List {
        /// App to list hostnames for
        #[arg(long)]
        app: String,
    },
    /// Verify domain ownership (manual, dns-txt, or http-01)
    Verify {
        /// Hostname to verify
        hostname: String,
        /// Verification method: manual, dns-txt, or http-01
        #[arg(long, default_value = "manual")]
        method: String,
    },
    /// Show details, verification status, and policy of a domain
    Show {
        /// Hostname to inspect
        hostname: String,
    },
}

/// The update subcommand tree (F10). V0 implements `check`, `apply`,
/// `rollback`, `history`, and — since doc 06 — `policy`, `pin` and
/// `unpin`. Manifest base URL defaults to
/// `https://releases.sovereignruntime.dev`.
#[derive(Subcommand, Debug)]
pub enum UpdateCmd {
    /// Check for a newer version (no download, no install)
    Check {
        /// Release channel (defaults to the host's policy channel)
        #[arg(long, value_enum)]
        channel: Option<UpdateChannelArg>,
        /// Manifest base URL (env: SOVEREIGN_UPDATE_MANIFEST)
        #[arg(long, env = "SOVEREIGN_UPDATE_MANIFEST")]
        manifest: Option<String>,
    },
    /// Download and apply a new version (atomic swap, previous binary is kept
    /// in the backup dir so `update rollback` can restore it)
    Apply {
        /// Release channel; defaults to the channel this host's policy
        /// follows. A channel the policy does not follow is refused.
        #[arg(long, value_enum)]
        channel: Option<UpdateChannelArg>,
        /// Target triple (e.g. x86_64-unknown-linux-musl); defaults to the
        /// current binary's triple
        #[arg(long)]
        target: Option<String>,
        /// Manifest base URL (env: SOVEREIGN_UPDATE_MANIFEST)
        #[arg(long, env = "SOVEREIGN_UPDATE_MANIFEST")]
        manifest: Option<String>,
        /// Don't actually swap; download + verify only
        #[arg(long)]
        no_swap: bool,
        /// Wait for the self-update job to settle, then report. Without
        /// this the command answers as soon as the job is submitted
        /// (`applied; restart required` is the job's to say).
        #[arg(long)]
        wait: bool,
        /// Override the host's update policy. The value is the audit
        /// reason, and a non-empty one is required: an override with no
        /// explanation is not auditable, so it is not accepted.
        #[arg(long, value_name = "REASON")]
        force: Option<String>,
    },
    /// Roll back to the previous version (looks up the last update record
    /// in `update_history`)
    Rollback {
        /// Reason for this rollback (required for non-interactive/audit logging)
        #[arg(long)]
        reason: Option<String>,
    },
    /// List recent update history (newest first)
    History {
        /// Maximum records to show
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },
    /// Show or change what this host is allowed to follow
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Hold this host at an exact version
    Pin {
        /// The version to hold at (e.g. 0.5.0)
        version: String,
    },
    /// Release the pin and follow the channel again
    Unpin,
}

/// `sovereign update policy` subcommands.
#[derive(Subcommand, Debug)]
pub enum PolicyCmd {
    /// Print the host's current update policy
    Show,
    /// Change the host's update policy. Only the flags you pass change.
    Set {
        /// Channel this host follows
        #[arg(long, value_enum)]
        channel: Option<UpdateChannelArg>,
        /// When new versions may be installed. `auto` parses but is
        /// refused: it is not permitted in this release (D5).
        #[arg(long, value_enum)]
        apply_policy: Option<ApplyPolicyArg>,
        /// How often the scheduled check runs (seconds; floor 3600)
        #[arg(long)]
        check_interval_secs: Option<u64>,
    },
}

/// The apply-policy argument. Mirrors
/// `sovereign_core::ports::update::ApplyPolicy`.
///
/// `Auto` is deliberately present in the enum even though this release
/// refuses it: an unimplemented policy must be *parseable and
/// refused*, not absent. Absent would mean the schema needed a
/// migration the day it was enabled, and the refusal would have to be
/// invented fresh with no audit trail behind it.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyPolicyArg {
    Never,
    OnRequest,
    Auto,
}

impl ApplyPolicyArg {
    pub fn to_apply_policy(self) -> sovereign_core::ports::update::ApplyPolicy {
        use sovereign_core::ports::update::ApplyPolicy;
        match self {
            ApplyPolicyArg::Never => ApplyPolicy::Never,
            ApplyPolicyArg::OnRequest => ApplyPolicy::OnRequest,
            ApplyPolicyArg::Auto => ApplyPolicy::Auto,
        }
    }
}

/// The update channel argument for the CLI. Mirrors
/// `sovereign_core::ports::update::UpdateChannel`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateChannelArg {
    Stable,
    Rc,
    Nightly,
}

impl UpdateChannelArg {
    pub fn to_update_channel(self) -> sovereign_core::ports::update::UpdateChannel {
        use sovereign_core::ports::update::UpdateChannel;
        match self {
            UpdateChannelArg::Stable => UpdateChannel::Stable,
            UpdateChannelArg::Rc => UpdateChannel::Rc,
            UpdateChannelArg::Nightly => UpdateChannel::Nightly,
        }
    }
}

impl Cli {
    /// Returns true if the user passed `--dry-run` (either globally or on
    /// the subcommand). F2 only has the global flag; F3+ subcommands may
    /// also accept it locally.
    #[allow(dead_code)]
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// The effective output format (resolves `Auto` to `Text` or `Json`
    /// based on TTY detection). See `output::Format::resolve`.
    pub fn effective_format(&self) -> Format {
        self.format
    }
}
