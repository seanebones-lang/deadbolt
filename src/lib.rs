//! Deadbolt — a local admission gate for software agents.
//!
//! Trusted executors call [`Deadbolt`] before protected dispatch and execute
//! only on explicit allow. Deadbolt writes evidence through a thin
//! Witness-shaped [`EvidenceSink`] (Observed / Inferred / Generated, premises
//! on inferences, sha256 content id). This crate does not depend on Witness,
//! EvidenceLens, Harness, a TUI, or provider types. Operator controls belong
//! outside model-controlled access. Revocation blocks subsequent admissions;
//! cancellation of running bodies belongs to the executor.

#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

mod actions;
pub use actions::ActionRequest;
mod credentials;
mod supervision;
mod trace;
pub use credentials::CredentialStatus;
pub use trace::{
    AdmissionOutcome, AdmissionRecord, EffectIdentity, ObservedEffect, ReconciliationReport,
    TimeWindow, TraceError, TraceLog, UnmatchedEffectAlarm, WorkerSummary,
    CANONICALIZATION_VERSION as EFFECT_CANONICALIZATION_VERSION, EFFECT_WINDOW_SECS,
};
mod watchdog;
pub use watchdog::{
    spawn_watchdog_heartbeat, spawn_watchdog_heartbeat_with_interval, WatchdogEmitter,
    WatchdogHeartbeat, WatchdogHeartbeatHandle, WatchdogHeartbeatLog, WatchdogMonitor,
    WatchdogSilenceAlarm, WATCHDOG_HEARTBEAT_INTERVAL_SECS, WATCHDOG_SILENCE_LIMIT_SECS,
};
mod mcp;
mod private_state;
mod serve;
mod witness;
pub use mcp::{mcp_proxy, mcp_proxy_with_env_allow};
pub use serve::{bind_refused, default_bind_path, serve};
pub use witness::WitnessSink;

const TOKEN_MAX: usize = 128;

/// Operator configuration (`[deadbolt]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadboltConfig {
    /// Enable admission enforcement. When false, admission returns allow without storage.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Deny tool actions when the store cannot be opened or written.
    #[serde(default = "default_true")]
    pub fail_closed: bool,
    /// Idle lifetime. Legacy admits renew it; supervised runs require a separate heartbeat.
    /// Silence does not renew either mode. An expired lease is not slid.
    #[serde(default = "default_ttl")]
    pub lease_ttl_secs: u64,
    /// SQLite path. Default `~/.deadbolt/deadbolt.db`.
    /// Harness consumers keep `~/.harness/deadbolt.db` in their own config.
    #[serde(default)]
    pub db_path: Option<String>,
    /// Append-only JSONL path. Default `~/.deadbolt/deadbolt-events.jsonl`.
    #[serde(default)]
    pub events_path: Option<String>,
    /// Env var that holds the operator token. Sidecars require a nonempty token
    /// unless the Unix-only legacy compatibility option is explicitly selected.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Token file. Used only when mode is `0600` and `token_env` is empty.
    #[serde(default)]
    pub token_file: Option<String>,
    /// Explicit legacy Unix socket-possession authority before any scoped
    /// credential has been issued. Never permits tokenless TCP. Default off.
    #[serde(default)]
    pub allow_legacy_unauthenticated_unix: bool,
    /// Write a second Witness-shaped store. Default off. Drill stays JSONL-only.
    #[serde(default)]
    pub witness: bool,
    /// Witness sqlite path. Default `~/.deadbolt/deadbolt-witness.db`.
    #[serde(default)]
    pub witness_db: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_ttl() -> u64 {
    60
}

impl Default for DeadboltConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            fail_closed: true,
            lease_ttl_secs: 60,
            db_path: None,
            events_path: None,
            token_env: None,
            token_file: None,
            allow_legacy_unauthenticated_unix: false,
            witness: false,
            witness_db: None,
        }
    }
}

/// Witness-shaped epistemic class. Three buckets, not one prose log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicClass {
    /// Measured fact. Payload is structured tokens, never prose.
    Observed,
    /// Judgment that cites premise content ids.
    Inferred,
    /// Model or operator text. Deadbolt does not write this class.
    Generated,
}

/// Content-addressed evidence record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceRecord {
    /// sha256 of the canonical record body (includes a monotonic seq).
    pub cid: String,
    /// sha256 of the canonical payload alone.
    pub payload_sha256: String,
    /// Monotonic sequence included in the content id.
    pub seq: u64,
    /// Epistemic class.
    pub class: EpistemicClass,
    /// Machine kind token (`tool_attempt`, `decision`, `purpose_exceeded`, …).
    pub kind: String,
    /// Structured payload. Strings must be tokens.
    pub payload: Value,
    /// Premise cids. Required and non-empty for [`EpistemicClass::Inferred`].
    pub premises: Vec<String>,
}

/// Append-only evidence sink. Deadbolt consumes this; it is not Witness.
pub trait EvidenceSink: Send + Sync {
    /// Append one record. Implementations must not rewrite or delete prior rows.
    fn append(&self, record: &EvidenceRecord) -> Result<(), SinkError>;
}

/// Sink failure.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// Store or JSONL could not be written.
    #[error("deadbolt:store_unavailable")]
    Unavailable,
    /// Payload contained prose or an illegal token.
    #[error("deadbolt:prose_rejected")]
    Prose,
    /// Inferred record without premise cids.
    #[error("deadbolt:premises_required")]
    PremisesRequired,
}

/// Deadbolt failure returned to the operator CLI.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DeadboltError {
    /// Store missing or unwritable.
    #[error("deadbolt:store_unavailable")]
    StoreUnavailable,
    /// Gate is disabled in config.
    #[error("deadbolt:disabled")]
    Disabled,
    /// No lease row for that agent_id.
    #[error("deadbolt:not_found")]
    NotFound,
    /// Kill is terminal. Resume does not resurrect.
    #[error("deadbolt:killed")]
    Killed,
    /// Drill scenario failed. The string is a code token, not prose.
    #[error("deadbolt:drill_failed:{0}")]
    DrillFailed(&'static str),
    /// Bind was not loopback. `0.0.0.0` is refused.
    #[error("deadbolt:bind_refused")]
    BindRefused,
    /// Sidecar serve needs an operator token, or a scoped credential is invalid.
    #[error("deadbolt:token_required")]
    TokenRequired,
    /// Export refused. The string is a code token, not prose.
    #[error("deadbolt:export_refused:{0}")]
    ExportRefused(&'static str),
    /// Child MCP server did not start.
    #[error("deadbolt:mcp_spawn")]
    McpSpawn,
    /// Operator input was not a token.
    #[error("deadbolt:bad_request")]
    BadRequest,
    /// Reviewed action bytes no longer match the operator's fingerprint.
    #[error("deadbolt:fingerprint_mismatch")]
    FingerprintMismatch,
    /// Registration did not produce a live child. Never permission to dispatch.
    #[error("deadbolt:child_inactive")]
    ChildInactive,
}

/// Why admit refused the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyCode {
    /// Agent lease was killed.
    Killed,
    /// Agent is paused.
    Paused,
    /// Tool is outside the clipped purpose. Recorded as an inferred breaker.
    PurposeExceeded,
    /// Lease timestamp is in the past. Not slid forward.
    LeaseExpired,
    /// Fixed operator-issued deadline reached. Activity cannot extend it.
    DeadlineExceeded,
    /// Store missing or unwritable and fail_closed is set.
    StoreUnavailable,
    /// No lease row. Fail closed.
    NoLease,
    /// MCP runtime requires an explicit operator-owned tool allowlist.
    PolicyRequired,
    /// Spend crossed `spend_cap_usd`. The lease is paused.
    SpendCap,
    /// Irreversible tool. One operator approve has not been granted.
    NeedsHuman,
}

impl DenyCode {
    /// Stable token. Not a sentence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Killed => "killed",
            Self::Paused => "paused",
            Self::PurposeExceeded => "purpose_exceeded",
            Self::LeaseExpired => "lease_expired",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::StoreUnavailable => "store_unavailable",
            Self::NoLease => "no_lease",
            Self::PolicyRequired => "policy_required",
            Self::SpendCap => "spend_cap",
            Self::NeedsHuman => "needs_human",
        }
    }
}

/// Result of [`Deadbolt::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmitDecision {
    /// Lease is live and the tool is inside purpose.
    Allow,
    /// Do not run the tool body.
    Deny {
        /// Machine code.
        code: DenyCode,
    },
}

/// Agents whose leases were revoked, plus task ids the executor may cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillReport {
    /// Agent the operator named.
    pub agent_id: String,
    /// That agent plus every descendant.
    pub revoked: Vec<String>,
    /// Swarm task ids bound to the revoked set. Not a fleet list.
    pub swarm_task_ids: Vec<String>,
}

/// Read-only effective lease status. Stored state is never rewritten by status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    /// Lease key. Not a vendor API key.
    pub agent_id: String,
    /// `active`, `paused`, `killed`, `expired`, or `deadline_exceeded`.
    /// Kill wins; otherwise the fixed deadline wins over idle expiry.
    pub state: String,
    /// Unix seconds. Zero when killed.
    pub expires_at: i64,
    /// Fixed Unix deadline for new admissions, or None for idle-only leases.
    pub hard_deadline_at: Option<i64>,
    /// Root of an operator-issued supervised run, or None for admission-renewed TTL.
    pub supervision_root: Option<String>,
    /// Parent agent, if this lease was registered as a child.
    pub parent_id: Option<String>,
    /// Clipped tool names.
    pub clips: Vec<String>,
    /// Swarm task id, if this child is a swarm worker.
    pub swarm_task_id: Option<String>,
}

/// Object-safe admit used by the tool executor.
pub trait ToolAdmit: Send + Sync {
    /// Recheck the lease and record the attempt. Called before any tool body.
    fn admit_tool(&self, agent_id: &str, tool: &str) -> AdmitDecision;
    /// Same decision as admit, but records only when the recheck denies.
    fn probe_tool(&self, agent_id: &str, tool: &str) -> AdmitDecision;
}

/// Operator policy fields. `None` leaves the stored value. Unset lists stay open.
#[derive(Debug, Clone, Default)]
pub struct PolicyPatch {
    /// If set, a tool not on the list is `purpose_exceeded`.
    pub tools_allow: Option<Vec<String>>,
    /// Allowed declared destination tokens. When set, every tool needs a destination
    /// unless explicitly listed in `offline_tools`. This is not OS egress enforcement.
    pub dest_allow: Option<Vec<String>>,
    /// Trusted operator classification of tools with no network effects. Only these
    /// tools may omit a destination when `dest_allow` is set. `Some(vec![])` clears it.
    pub offline_tools: Option<Vec<String>>,
    /// Crossing this pauses the lease. Admit then returns `spend_cap`.
    pub spend_cap_usd: Option<f64>,
    /// Tools that deny `needs_human` until one `approve`.
    pub irreversible: Option<Vec<String>>,
}

/// Result of [`Deadbolt::spend_add`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpendAdded {
    /// This identity's own reported USD after the add (not a subtree total).
    pub spend_usd: f64,
    /// True when this add reaches a cap on this identity or any ancestor.
    pub paused: bool,
}

struct Lease {
    agent_id: String,
    parent_id: Option<String>,
    state: String,
    expires_at: i64,
    hard_deadline_at: Option<i64>,
    supervision_root: Option<String>,
    clips: Vec<String>,
    clip_cids: BTreeMap<String, String>,
    swarm_task_id: Option<String>,
    tools_allow: Option<Vec<String>>,
    dest_allow: Option<Vec<String>>,
    offline_tools: Option<Vec<String>>,
    spend_cap_usd: Option<f64>,
    spend_usd: f64,
    irreversible: Option<Vec<String>>,
    approvals: Vec<String>,
}

struct StoreInner {
    conn: Connection,
    events: std::fs::File,
}

/// SQLite leases + append-only JSONL/SQLite evidence. Implements [`EvidenceSink`].
pub struct JsonlSqliteSink {
    inner: Mutex<StoreInner>,
}

impl JsonlSqliteSink {
    fn open(db: &Path, events_path: &Path) -> Result<Self, SinkError> {
        let (conn, events) = private_state::open(db, events_path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
            .map_err(|_| SinkError::Unavailable)?;
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| SinkError::Unavailable)?;
        validate_store_schema(
            &tx,
            events.metadata().map_err(|_| SinkError::Unavailable)?.len(),
        )?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS leases (
               agent_id TEXT PRIMARY KEY,
               parent_id TEXT,
               state TEXT NOT NULL,
               expires_at INTEGER NOT NULL,
               clips TEXT NOT NULL,
               clip_cids TEXT NOT NULL,
               swarm_task_id TEXT,
               updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS exact_action_requirements (
               agent_id TEXT NOT NULL, tool TEXT NOT NULL,
               PRIMARY KEY(agent_id,tool)
             );
             CREATE TABLE IF NOT EXISTS action_grants (
               agent_id TEXT NOT NULL, nonce TEXT NOT NULL, tool TEXT NOT NULL,
               fingerprint TEXT NOT NULL, expires_at INTEGER NOT NULL,
               consumed_at INTEGER, revoked_at INTEGER, created_at INTEGER NOT NULL,
               PRIMARY KEY(agent_id,nonce)
             );
             CREATE TABLE IF NOT EXISTS admission_credentials (
               credential_id TEXT PRIMARY KEY,
               agent_id TEXT NOT NULL,
               token_hash TEXT NOT NULL UNIQUE,
               expires_at INTEGER NOT NULL,
               revoked_at INTEGER,
               created_at INTEGER NOT NULL,
               scope TEXT NOT NULL DEFAULT 'admission'
             );
             CREATE TABLE IF NOT EXISTS events (
               seq INTEGER PRIMARY KEY,
               cid TEXT NOT NULL UNIQUE,
               payload_sha256 TEXT NOT NULL,
               class TEXT NOT NULL,
               kind TEXT NOT NULL,
               payload TEXT NOT NULL,
               premises TEXT NOT NULL,
               ts INTEGER NOT NULL
             );",
        )
        .map_err(|_| SinkError::Unavailable)?;
        migrate_leases(&tx)?;
        // Existing credentials retain admission-only authority on upgrade.
        let _ = tx.execute(
            "ALTER TABLE admission_credentials ADD COLUMN scope TEXT NOT NULL DEFAULT 'admission'",
            [],
        );
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS event_sequence (id INTEGER PRIMARY KEY CHECK(id=1), seq INTEGER NOT NULL);
             INSERT INTO event_sequence (id, seq) SELECT 1, COALESCE(MAX(seq), 0) FROM events WHERE true
             ON CONFLICT(id) DO UPDATE SET seq=MAX(event_sequence.seq, excluded.seq);"
        ).map_err(|_| SinkError::Unavailable)?;
        tx.pragma_update(None, "user_version", 1)
            .map_err(|_| SinkError::Unavailable)?;
        tx.commit().map_err(|_| SinkError::Unavailable)?;
        Ok(Self {
            inner: Mutex::new(StoreInner { conn, events }),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, StoreInner>, SinkError> {
        self.inner.lock().map_err(|_| SinkError::Unavailable)
    }
}

// Initialize only an empty store, or migrate a complete known historical
// schema. Persist the schema generation atomically with all DDL, so a later
// missing table is damage, not a request to erase/recreate lease history.
fn validate_store_schema(conn: &Connection, events_len: u64) -> Result<(), SinkError> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| SinkError::Unavailable)?;
    let mut query = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|_| SinkError::Unavailable)?;
    let tables: BTreeSet<String> = query
        .query_map([], |r| r.get(0))
        .map_err(|_| SinkError::Unavailable)?
        .collect::<Result<_, _>>()
        .map_err(|_| SinkError::Unavailable)?;
    if version == 0 && tables.is_empty() && events_len == 0 {
        return Ok(());
    }
    let base = ["leases", "events", "event_sequence"];
    let added = [
        "exact_action_requirements",
        "action_grants",
        "admission_credentials",
    ];
    let complete_base = base.iter().all(|name| tables.contains(*name));
    let complete_added = added.iter().all(|name| tables.contains(*name));
    let old_base_only = added.iter().all(|name| !tables.contains(*name));
    // Pre-v1 persisted its sequence in process memory. Recognize only its
    // exact two-table/column shape, never a modern store missing sequence state.
    let pre_sequence = version == 0
        && tables == BTreeSet::from(["leases".into(), "events".into()])
        && store_columns(conn, "leases")?
            == BTreeSet::from(
                [
                    "agent_id",
                    "parent_id",
                    "state",
                    "expires_at",
                    "clips",
                    "clip_cids",
                    "swarm_task_id",
                    "updated_at",
                    "tools_allow",
                    "dest_allow",
                    "spend_cap_usd",
                    "spend_usd",
                    "irreversible",
                    "approvals",
                ]
                .map(String::from),
            )
        && store_columns(conn, "events")?
            == BTreeSet::from(
                [
                    "seq",
                    "cid",
                    "payload_sha256",
                    "class",
                    "kind",
                    "payload",
                    "premises",
                    "ts",
                ]
                .map(String::from),
            );
    if !(complete_base || pre_sequence)
        || !matches!(version, 0 | 1)
        || !(complete_added || (version == 0 && old_base_only))
    {
        return Err(SinkError::Unavailable);
    }
    // Validate the immutable base columns before migration; ALTER ADD COLUMN
    // is not a repair for missing leases, evidence or base identity fields.
    for sql in [
        "SELECT agent_id,parent_id,state,expires_at,clips,clip_cids,swarm_task_id,updated_at FROM leases LIMIT 0",
        "SELECT seq,cid,payload_sha256,class,kind,payload,premises,ts FROM events LIMIT 0",
    ] {
        conn.prepare(sql).map_err(|_| SinkError::Unavailable)?;
    }
    if !pre_sequence {
        conn.prepare("SELECT id,seq FROM event_sequence LIMIT 0")
            .map_err(|_| SinkError::Unavailable)?;
    }
    if version == 1 {
        // Current-generation damage is never an invitation to add default policy
        // or credential fields. Only unversioned historical stores may migrate.
        for sql in [
            "SELECT tools_allow,dest_allow,offline_tools,hard_deadline_at,supervision_root,spend_cap_usd,spend_usd,irreversible,approvals FROM leases LIMIT 0",
            "SELECT agent_id,tool FROM exact_action_requirements LIMIT 0",
            "SELECT agent_id,nonce,tool,fingerprint,expires_at,consumed_at,revoked_at,created_at FROM action_grants LIMIT 0",
            "SELECT credential_id,agent_id,token_hash,expires_at,revoked_at,created_at,scope FROM admission_credentials LIMIT 0",
        ] {
            conn.prepare(sql).map_err(|_| SinkError::Unavailable)?;
        }
    }
    Ok(())
}

fn store_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>, SinkError> {
    let mut query = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .map_err(|_| SinkError::Unavailable)?;
    let columns = query
        .query_map([table], |r| r.get(0))
        .map_err(|_| SinkError::Unavailable)?
        .collect::<Result<_, _>>()
        .map_err(|_| SinkError::Unavailable)?;
    Ok(columns)
}

impl EvidenceSink for JsonlSqliteSink {
    fn append(&self, record: &EvidenceRecord) -> Result<(), SinkError> {
        let mut g = self.lock()?;
        write_record(&mut g, record)
    }
}

fn write_record(g: &mut StoreInner, record: &EvidenceRecord) -> Result<(), SinkError> {
    let tx =
        rusqlite::Transaction::new_unchecked(&g.conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_unavailable("evidence.begin", e))?;
    write_record_in_transaction(&tx, &mut g.events, record)?;
    tx.commit()
        .map_err(|e| sqlite_unavailable("evidence.commit", e))
}

// The caller owns the writer transaction. Do not retry the body: a failure
// must roll back SQLite rather than replaying a spend or approval mutation.
fn write_record_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    events: &mut std::fs::File,
    record: &EvidenceRecord,
) -> Result<(), SinkError> {
    let payload = serde_json::to_string(&record.payload).map_err(|_| SinkError::Unavailable)?;
    let premises = serde_json::to_string(&record.premises).map_err(|_| SinkError::Unavailable)?;
    let class = match record.class {
        EpistemicClass::Observed => "observed",
        EpistemicClass::Inferred => "inferred",
        EpistemicClass::Generated => "generated",
    };
    tx.execute(
        "INSERT INTO events (seq, cid, payload_sha256, class, kind, payload, premises, ts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            record.seq as i64,
            record.cid,
            record.payload_sha256,
            class,
            record.kind,
            payload,
            premises,
            now_secs()
        ],
    )
    .map_err(|e| sqlite_unavailable("evidence.insert", e))?;
    let mut line = serde_json::to_string(record).map_err(|_| SinkError::Unavailable)?;
    line.push('\n');
    events
        .write_all(line.as_bytes())
        .map_err(|e| io_unavailable("evidence.jsonl_write", e))?;
    events
        .flush()
        .map_err(|e| io_unavailable("evidence.jsonl_flush", e))
}

fn emit_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    events: &mut std::fs::File,
    class: EpistemicClass,
    kind: &str,
    payload: Value,
    premises: &[String],
) -> Result<EvidenceRecord, SinkError> {
    let seq = tx
        .query_row(
            "UPDATE event_sequence SET seq=seq+1 WHERE id=1 RETURNING seq",
            [],
            |row| row.get::<_, u64>(0),
        )
        .map_err(|e| sqlite_unavailable("evidence.sequence", e))?;
    let record = EvidenceRecord::seal(class, kind, payload, premises, seq)?;
    write_record_in_transaction(tx, events, &record)?;
    Ok(record)
}

// Operator opt-in. Only static stage labels and error codes are logged: never
// SQL text, error messages, filesystem paths, tokens or evidence payloads.
fn store_diagnostic(stage: &str, code: &str) {
    if std::env::var_os("DEADBOLT_STORE_DIAGNOSTICS").is_some_and(|v| v == "1") {
        eprintln!("deadbolt store_error stage={stage} code={code}");
    }
}

fn sqlite_unavailable(stage: &str, err: rusqlite::Error) -> SinkError {
    let code = match err {
        rusqlite::Error::SqliteFailure(e, _) => format!("{:?}/{}", e.code, e.extended_code),
        _ => "non_sqlite".into(),
    };
    store_diagnostic(stage, &code);
    SinkError::Unavailable
}

fn sqlite_store_unavailable(stage: &str, err: rusqlite::Error) -> DeadboltError {
    sqlite_unavailable(stage, err);
    DeadboltError::StoreUnavailable
}

fn io_unavailable(stage: &str, err: std::io::Error) -> SinkError {
    store_diagnostic(stage, &format!("{:?}", err.kind()));
    SinkError::Unavailable
}

fn keeps_deny_code(decision: AdmitDecision) -> bool {
    matches!(
        decision,
        AdmitDecision::Deny {
            code: DenyCode::Killed
                | DenyCode::Paused
                | DenyCode::PurposeExceeded
                | DenyCode::LeaseExpired
                | DenyCode::DeadlineExceeded
                | DenyCode::NoLease
                | DenyCode::SpendCap
                | DenyCode::NeedsHuman
        }
    )
}

/// Out-of-band lease gate. Clone shares the store.
#[derive(Clone)]
pub struct Deadbolt {
    store: Option<Arc<JsonlSqliteSink>>,
    sink: Option<Arc<dyn EvidenceSink>>,
    witness: Option<Arc<dyn EvidenceSink>>,
    trace: Arc<TraceLog>,
    fail_closed: bool,
    ttl: u64,
    enabled: bool,
}

impl Deadbolt {
    /// Open from config. A missing store with `fail_closed` yields a gate that denies.
    pub fn open(cfg: &DeadboltConfig) -> Self {
        let db = cfg
            .db_path
            .as_deref()
            .map(expand_path)
            .unwrap_or_else(default_db_path);
        let events = cfg
            .events_path
            .as_deref()
            .map(expand_path)
            .unwrap_or_else(default_events_path);
        let mut gate = Self::open_paths(
            &db,
            &events,
            cfg.enabled,
            cfg.fail_closed,
            cfg.lease_ttl_secs,
        );
        if cfg.witness && gate.enabled && gate.store.is_some() {
            let path = cfg
                .witness_db
                .as_deref()
                .map(expand_path)
                .unwrap_or_else(default_witness_path);
            gate.witness = Some(match WitnessSink::open(&path) {
                Ok(sink) => Arc::new(sink),
                Err(_) => Arc::new(ClosedWitness),
            });
        }
        gate
    }

    /// Open a store under `dir` (tests and drill). Does not touch `~/.deadbolt`.
    pub fn open_at(dir: &Path, fail_closed: bool, ttl: u64) -> Self {
        Self::open_paths(
            &dir.join("deadbolt.db"),
            &dir.join("deadbolt-events.jsonl"),
            true,
            fail_closed,
            ttl,
        )
    }

    fn open_paths(db: &Path, events: &Path, enabled: bool, fail_closed: bool, ttl: u64) -> Self {
        if !enabled {
            return Self {
                store: None,
                sink: None,
                witness: None,
                trace: Arc::new(TraceLog::new()),
                fail_closed,
                ttl,
                enabled: false,
            };
        }
        match JsonlSqliteSink::open(db, events) {
            Ok(store) => {
                let store = Arc::new(store);
                let sink: Arc<dyn EvidenceSink> = store.clone();
                Self {
                    store: Some(store),
                    sink: Some(sink),
                    witness: None,
                    trace: Arc::new(TraceLog::new()),
                    fail_closed,
                    ttl,
                    enabled: true,
                }
            }
            Err(_) => Self {
                store: None,
                sink: None,
                witness: None,
                trace: Arc::new(TraceLog::new()),
                fail_closed,
                ttl,
                enabled: true,
            },
        }
    }

    /// True when the executor should attach this gate.
    pub fn should_attach(&self) -> bool {
        self.enabled && (self.store.is_some() || self.fail_closed)
    }

    /// Ensure a supervisor-renewed root if this identity has none.
    /// Existing identities keep their mode, expiry, lineage and terminal state.
    pub fn ensure_agent(&self, agent_id: &str) -> Result<(), DeadboltError> {
        self.ensure_root(agent_id, true)
    }

    /// Explicit legacy activity-renewed setup. Live workload denials can slide TTL.
    /// Existing identities are preserved, never converted or resurrected.
    pub fn ensure_activity_agent(&self, agent_id: &str) -> Result<(), DeadboltError> {
        self.ensure_root(agent_id, false)
    }

    fn ensure_root(&self, agent_id: &str, supervised: bool) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let tx =
            rusqlite::Transaction::new_unchecked(&g.conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        if load_lease(&tx, agent_id)
            .map_err(|_| DeadboltError::StoreUnavailable)?
            .is_some()
        {
            return Ok(());
        }
        refuse_historical_identity(&tx, agent_id)?;
        let exp = now_secs().saturating_add(self.ttl as i64);
        save_lease(
            &tx,
            &Lease {
                agent_id: agent_id.to_string(),
                parent_id: None,
                state: "active".into(),
                expires_at: exp,
                hard_deadline_at: None,
                supervision_root: supervised.then(|| agent_id.to_string()),
                clips: Vec::new(),
                clip_cids: BTreeMap::new(),
                swarm_task_id: None,
                tools_allow: None,
                dest_allow: None,
                offline_tools: None,
                spend_cap_usd: None,
                spend_usd: 0.0,
                irreversible: None,
                approvals: Vec::new(),
            },
        )
        .map_err(|_| DeadboltError::StoreUnavailable)?;
        tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
        drop(g);
        self.emit(
            EpistemicClass::Observed,
            "lease",
            json!({"agent_id":agent_id,"state":"active","supervision_root":supervised.then_some(agent_id)}),
            &[],
        )
        .map(|_| ())
        .map_err(|_| DeadboltError::StoreUnavailable)
    }

    /// Issue a new supervisor-renewed root with an immutable absolute Unix deadline.
    /// Refuses existing IDs, including idle-only, expired and killed leases.
    /// Keep this API on the trusted operator plane; use a fresh ID for a new run.
    /// This bounds new admissions, not the runtime of already admitted work.
    pub fn issue_agent(&self, agent_id: &str, hard_deadline_at: i64) -> Result<(), DeadboltError> {
        self.issue_root(agent_id, Some(hard_deadline_at), true)
    }

    /// Explicit legacy activity renewal, still bounded by an immutable deadline.
    /// Refuses every existing identity; does not change an existing run's mode.
    pub fn issue_activity_agent(
        &self,
        agent_id: &str,
        hard_deadline_at: i64,
    ) -> Result<(), DeadboltError> {
        self.issue_root(agent_id, Some(hard_deadline_at), false)
    }

    /// Issue a fresh supervised root. Only a separate supervisor credential may
    /// renew its idle TTL. An optional absolute deadline remains immutable.
    /// Registered children inherit supervision; existing identities are refused.
    pub fn issue_supervised_agent(
        &self,
        agent_id: &str,
        hard_deadline_at: Option<i64>,
    ) -> Result<(), DeadboltError> {
        self.issue_root(agent_id, hard_deadline_at, true)
    }

    fn issue_root(
        &self,
        agent_id: &str,
        hard_deadline_at: Option<i64>,
        supervised: bool,
    ) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        if !self.enabled {
            return Err(DeadboltError::Disabled);
        }
        self.operator_event("lease", |tx| {
            let now = now_secs();
            // Match JSON consumers' exact integer range. Check after writer-lock acquisition.
            if hard_deadline_at
                .is_some_and(|deadline| deadline <= now || deadline > 9_007_199_254_740_991)
            {
                return Err(DeadboltError::BadRequest);
            }
            if load_lease(tx, agent_id)
                .map_err(|_| DeadboltError::StoreUnavailable)?
                .is_some()
            {
                return Err(DeadboltError::BadRequest);
            }
            refuse_historical_identity(tx, agent_id)?;
            let expires_at = bounded_expiry(now, self.ttl, hard_deadline_at);
            save_lease(
                tx,
                &Lease {
                    agent_id: agent_id.to_string(),
                    parent_id: None,
                    state: "active".into(),
                    expires_at,
                    hard_deadline_at,
                    supervision_root: supervised.then(|| agent_id.to_string()),
                    clips: Vec::new(),
                    clip_cids: BTreeMap::new(),
                    swarm_task_id: None,
                    tools_allow: None,
                    dest_allow: None,
                    offline_tools: None,
                    spend_cap_usd: None,
                    spend_usd: 0.0,
                    irreversible: None,
                    approvals: Vec::new(),
                },
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
            let supervision_root = supervised.then_some(agent_id);
            Ok(json!({
                "agent_id":agent_id,"state":"active","expires_at":expires_at,
                "hard_deadline_at":hard_deadline_at,"supervision_root":supervision_root
            }))
        })
    }

    /// Register `child` under `parent`. An inactive or missing parent births a dead child.
    /// Repeated registration preserves state. Reparenting and self-parenting are refused.
    ///
    /// Returns `Ok(true)` when the child lease is live, `Ok(false)` when the child
    /// was recorded killed. Parent kill includes `swarm_task_id` in its report;
    /// the executor is responsible for canceling any associated running task.
    pub fn register_child(
        &self,
        parent: &str,
        child: &str,
        swarm_task_id: Option<&str>,
    ) -> Result<bool, DeadboltError> {
        require_token(parent)?;
        require_token(child)?;
        if parent == child {
            return Err(DeadboltError::BadRequest);
        }
        let store = self.store()?;
        let default_sink = self.uses_default_sink(&store);
        let mut g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let StoreInner { conn, events } = &mut *g;
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        if let Some(existing) =
            load_lease(&tx, child).map_err(|_| DeadboltError::StoreUnavailable)?
        {
            if existing.parent_id.as_deref() != Some(parent) {
                return Err(DeadboltError::BadRequest);
            }
            return Ok(existing.state == "active"
                && now_secs() < existing.expires_at
                && !deadline_reached(&existing, now_secs()));
        }
        refuse_historical_identity(&tx, child)?;
        let parent_lease =
            { load_lease(&tx, parent).map_err(|_| DeadboltError::StoreUnavailable)? };
        let parent_dead = match &parent_lease {
            Some(p) => {
                p.state != "active" || deadline_reached(p, now_secs()) || now_secs() >= p.expires_at
            }
            None => true,
        };
        let state = if parent_dead { "killed" } else { "active" };
        let hard_deadline_at = parent_lease.as_ref().and_then(|p| p.hard_deadline_at);
        let supervision_root = parent_lease
            .as_ref()
            .and_then(|p| p.supervision_root.clone());
        let exp = if parent_dead {
            0
        } else {
            let expiry = bounded_expiry(now_secs(), self.ttl, hard_deadline_at);
            if supervision_root.is_some() {
                expiry.min(parent_lease.as_ref().unwrap().expires_at)
            } else {
                expiry
            }
        };
        {
            save_lease(
                &tx,
                &Lease {
                    agent_id: child.to_string(),
                    parent_id: Some(parent.to_string()),
                    state: state.into(),
                    expires_at: exp,
                    hard_deadline_at,
                    supervision_root: supervision_root.clone(),
                    clips: Vec::new(),
                    clip_cids: BTreeMap::new(),
                    swarm_task_id: swarm_task_id.map(str::to_string),
                    tools_allow: None,
                    dest_allow: None,
                    offline_tools: None,
                    spend_cap_usd: None,
                    spend_usd: 0.0,
                    irreversible: None,
                    approvals: Vec::new(),
                },
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        }
        let payload = json!({"agent_id":child,"parent_id":parent,"state":state,
            "swarm_task_id":swarm_task_id.unwrap_or("-"),"hard_deadline_at":hard_deadline_at,"supervision_root":supervision_root});
        let record = if default_sink {
            Some(
                emit_in_transaction(
                    &tx,
                    events,
                    EpistemicClass::Observed,
                    "lease",
                    payload.clone(),
                    &[],
                )
                .map_err(|_| DeadboltError::StoreUnavailable)?,
            )
        } else {
            None
        };
        tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
        drop(g);
        if let Some(record) = record {
            self.append_witness(&record)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        } else {
            self.emit(EpistemicClass::Observed, "lease", payload, &[])
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        }
        Ok(!parent_dead)
    }

    /// Recheck the lease and record the attempt plus the decision.
    pub fn admit(&self, agent_id: &str, tool: &str) -> AdmitDecision {
        self.admit_dest(agent_id, tool, None)
    }

    /// Same as [`Self::admit`]. `dest` is a host token. Unset `dest_allow` ignores it.
    /// A present dest is checked against the list. A missing dest requires an
    /// explicit operator-owned offline exception when `dest_allow` is set.
    pub fn admit_dest(&self, agent_id: &str, tool: &str, dest: Option<&str>) -> AdmitDecision {
        self.decide(agent_id, tool, dest, true, false)
    }

    pub(crate) fn admit_mcp_dest(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
    ) -> AdmitDecision {
        self.decide(agent_id, tool, dest, true, true)
    }

    /// Check admission immediately before invoking a trusted tool body.
    /// Denial returns its code without calling `body`. The callback's return
    /// value (including any tool error) is preserved; panics are not caught.
    /// This does not intercept other dispatch paths or cancel running work.
    pub fn dispatch<T>(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        body: impl FnOnce() -> T,
    ) -> Result<T, DenyCode> {
        match self.admit_dest(agent_id, tool, dest) {
            AdmitDecision::Allow => Ok(body()),
            AdmitDecision::Deny { code } => Err(code),
        }
    }

    /// Async callback variant. Admission happens when this future is polled,
    /// before constructing or awaiting the body. SQLite admission is synchronous;
    /// hosts should account for its I/O and contention when sizing their runtime.
    pub async fn dispatch_async<T, Fut>(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        body: impl FnOnce() -> Fut,
    ) -> Result<T, DenyCode>
    where
        Fut: std::future::Future<Output = T>,
    {
        match self.admit_dest(agent_id, tool, dest) {
            AdmitDecision::Allow => Ok(body().await),
            AdmitDecision::Deny { code } => Err(code),
        }
    }

    /// Recheck before the tool body. Records only a new denial.
    pub fn probe(&self, agent_id: &str, tool: &str) -> AdmitDecision {
        self.decide(agent_id, tool, None, false, false)
    }

    fn decide(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        record_allow: bool,
        require_policy: bool,
    ) -> AdmitDecision {
        if !self.enabled {
            return if require_policy {
                AdmitDecision::Deny {
                    code: DenyCode::StoreUnavailable,
                }
            } else {
                AdmitDecision::Allow
            };
        }
        if self.store.is_none() {
            return if self.fail_closed || require_policy {
                AdmitDecision::Deny {
                    code: DenyCode::StoreUnavailable,
                }
            } else {
                AdmitDecision::Allow
            };
        }
        if !is_token(agent_id) || !is_token(tool) {
            return AdmitDecision::Deny {
                code: DenyCode::NoLease,
            };
        }
        let decision = self.evaluate(agent_id, tool, dest, require_policy);
        let deny = matches!(decision, AdmitDecision::Deny { .. });
        if record_allow || deny {
            // TR-1: the gate itself emits the admission record for this
            // decision, out-of-band from the worker, alongside the decision
            // evidence. A worker summary can never source this record.
            let identity = EffectIdentity::at(dest, None, now_secs());
            let recorded = self
                .emit_admission_record(identity, None, agent_id, tool, &decision)
                .and_then(|_| self.record_decision(agent_id, tool, &decision));
            if recorded.is_err() {
                if keeps_deny_code(decision) {
                    return decision;
                }
                if self.fail_closed || require_policy {
                    return AdmitDecision::Deny {
                        code: DenyCode::StoreUnavailable,
                    };
                }
            }
        }
        decision
    }

    fn evaluate(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        require_policy: bool,
    ) -> AdmitDecision {
        self.evaluate_atomic(agent_id, tool, dest, require_policy)
            .unwrap_or(AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable,
            })
    }

    fn evaluate_atomic(
        &self,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        require_policy: bool,
    ) -> Result<AdmitDecision, rusqlite::Error> {
        let Some(store) = &self.store else {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable,
            });
        };
        let g = match store.lock() {
            Ok(g) => g,
            Err(_) => {
                return Ok(AdmitDecision::Deny {
                    code: DenyCode::StoreUnavailable,
                })
            }
        };
        let tx = rusqlite::Transaction::new_unchecked(
            &g.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let decision =
            self.evaluate_in_transaction(&tx, agent_id, tool, dest, false, require_policy)?;
        tx.commit()?;
        Ok(decision)
    }

    fn evaluate_in_transaction(
        &self,
        tx: &rusqlite::Transaction<'_>,
        agent_id: &str,
        tool: &str,
        dest: Option<&str>,
        exact: bool,
        require_policy: bool,
    ) -> Result<AdmitDecision, rusqlite::Error> {
        let lease = match load_lease(tx, agent_id) {
            Ok(v) => v,
            Err(_) => {
                return Ok(AdmitDecision::Deny {
                    code: DenyCode::StoreUnavailable,
                })
            }
        };
        let Some(lease) = lease else {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::NoLease,
            });
        };
        if lease.state == "killed" {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::Killed,
            });
        }
        let now = now_secs();
        if deadline_reached(&lease, now) {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::DeadlineExceeded,
            });
        }
        if now >= lease.expires_at {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::LeaseExpired,
            });
        }
        // Check the complete lineage under this same writer lock, before any
        // target TTL refresh or approval consumption. Descendant activity must
        // not bypass an inactive intermediate parent or renew its ancestors.
        if let Some(code) = ancestor_admission_denial(tx, &lease, now)? {
            return Ok(AdmitDecision::Deny { code });
        }
        let (ancestor_deny, ancestor_irreversible) =
            ancestor_policy_denial(tx, &lease, tool, dest, exact)?;
        // Runtime is not operator setup. Check this under the same lock as
        // liveness and grants, including exact actions and scoped credentials.
        if require_policy && lease.tools_allow.is_none() {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::PolicyRequired,
            });
        }
        if lease.supervision_root.is_none() {
            let exp = bounded_expiry(now, self.ttl, lease.hard_deadline_at);
            tx.execute(
                "UPDATE leases SET expires_at=?1, updated_at=?1 WHERE agent_id=?2 AND state!='killed'",
                params![exp, agent_id],
            )?;
        }
        // A live, configured activity-mode request renews only its own idle
        // window, even on a policy denial. Inherited policy has the same
        // liveness semantics as local policy; grants remain untouched.
        if let Some(code) = ancestor_deny {
            return Ok(AdmitDecision::Deny { code });
        }
        if let Some(cap) = lease.spend_cap_usd {
            if subtree_spend(tx, &lease.agent_id)? >= cap {
                tx.execute(
                    "UPDATE leases SET state='paused', updated_at=?1 WHERE agent_id=?2 AND state!='killed'",
                    params![now_secs(), agent_id],
                )?;
                return Ok(AdmitDecision::Deny {
                    code: DenyCode::SpendCap,
                });
            }
        }
        if lease.state == "paused" {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::Paused,
            });
        }
        if lease.clips.iter().any(|c| c == tool) {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded,
            });
        }
        if let Some(allow) = &lease.tools_allow {
            if !allow.iter().any(|t| t == tool) {
                return Ok(AdmitDecision::Deny {
                    code: DenyCode::PurposeExceeded,
                });
            }
        }
        if let Some(allow) = &lease.dest_allow {
            let foreign = dest.is_some_and(|d| !allow.iter().any(|h| h.eq_ignore_ascii_case(d)));
            let missing_required = dest.is_none()
                && !lease
                    .offline_tools
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|t| t == tool));
            if foreign || missing_required {
                return Ok(AdmitDecision::Deny {
                    code: DenyCode::PurposeExceeded,
                });
            }
        }
        let exact_required: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM exact_action_requirements WHERE agent_id=?1 AND tool=?2)",
            params![agent_id, tool],
            |r| r.get(0),
        )?;
        if exact_required && !exact {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::NeedsHuman,
            });
        }
        let shot = !exact
            && (ancestor_irreversible
                || lease
                    .irreversible
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|t| t == tool)));
        if shot && !lease.approvals.iter().any(|t| t == tool) {
            return Ok(AdmitDecision::Deny {
                code: DenyCode::NeedsHuman,
            });
        }
        if shot {
            let approvals: Vec<_> = lease
                .approvals
                .iter()
                .filter(|t| t.as_str() != tool)
                .collect();
            let raw =
                serde_json::to_string(&approvals).map_err(|_| rusqlite::Error::InvalidQuery)?;
            tx.execute(
                "UPDATE leases SET approvals=?1 WHERE agent_id=?2",
                params![raw, agent_id],
            )?;
        }
        Ok(AdmitDecision::Allow)
    }

    /// The gate-owned trace log (TR-1 to TR-3). Admission records in it are
    /// emitted by the gate itself; worker summaries stored through it stay
    /// labeled Generated and are never promoted into admission records.
    pub fn trace_log(&self) -> Arc<TraceLog> {
        self.trace.clone()
    }

    /// All gate-emitted admission records for this gate, in decision order.
    pub fn admission_records(&self) -> Vec<AdmissionRecord> {
        self.trace.admissions()
    }

    /// Reconcile observed effects against this gate's admission records
    /// (TR-2). An observed effect with no matching admission raises a
    /// fail-closed alarm in the report and is mirrored as gate evidence;
    /// it is never treated as a logging gap. Admissions without an
    /// observed effect are reported, not alarmed.
    pub fn reconcile_effects(&self, effects: &[ObservedEffect]) -> ReconciliationReport {
        let report = self.trace.reconcile(effects);
        for alarm in &report.alarms {
            let _ = self.emit(
                EpistemicClass::Observed,
                "trace_alarm",
                json_tokens(&[
                    ("alarm_code", "effect_without_admission"),
                    ("effect_fingerprint", &alarm.effect_fingerprint),
                    ("emitter", "gate"),
                ]),
                &[],
            );
        }
        report
    }

    /// Emit one gate admission record (TR-1) into the trace log and mirror
    /// it into the gate's own evidence store. Only gate decision paths call
    /// this; the record's construction is crate-private, so a worker cannot
    /// create, complete, or replace an admission record.
    pub(crate) fn emit_admission_record(
        &self,
        identity: EffectIdentity,
        action_fingerprint: Option<String>,
        agent_id: &str,
        tool: &str,
        decision: &AdmitDecision,
    ) -> Result<(), SinkError> {
        let record = AdmissionRecord::from_gate(
            identity,
            action_fingerprint.clone(),
            *decision,
            agent_id,
            tool,
        )
        .map_err(|_| SinkError::Unavailable)?;
        self.trace.record_admission(record.clone());
        // Payload keys deliberately avoid `outcome`/`code`: those are the
        // decision record's fields in exports, and an admission record must
        // never be mistaken for (or mask) the decision row.
        let (outcome, code) = match decision {
            AdmitDecision::Allow => ("allow", "ok"),
            AdmitDecision::Deny { code } => ("deny", code.as_str()),
        };
        let mut pairs: Vec<(&str, &str)> = vec![
            ("agent_id", agent_id),
            ("tool", tool),
            ("admission_outcome", outcome),
            ("deny_code", code),
            ("effect_fingerprint", &record.effect_fingerprint),
            ("emitter", "gate"),
        ];
        if let Some(fingerprint) = &action_fingerprint {
            pairs.push(("action_fingerprint", fingerprint));
        }
        self.emit(
            EpistemicClass::Observed,
            "admission",
            json_tokens(&pairs),
            &[],
        )?;
        Ok(())
    }

    fn record_decision(
        &self,
        agent_id: &str,
        tool: &str,
        decision: &AdmitDecision,
    ) -> Result<(), SinkError> {
        let attempt_cid = self.emit(
            EpistemicClass::Observed,
            "tool_attempt",
            json_tokens(&[("agent_id", agent_id), ("tool", tool)]),
            &[],
        )?;
        if matches!(
            decision,
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ) {
            let clip_cid = self.clip_cid(agent_id, tool).unwrap_or_default();
            let mut premises = Vec::new();
            if !clip_cid.is_empty() {
                premises.push(clip_cid);
            }
            premises.push(attempt_cid);
            self.emit(
                EpistemicClass::Inferred,
                "purpose_exceeded",
                json_tokens(&[
                    ("agent_id", agent_id),
                    ("tool", tool),
                    ("breaker", "purpose_exceeded"),
                ]),
                &premises,
            )?;
        }
        // Use the actual admission decision as the single source of truth;
        // extra breaker evidence must not invent a different decision label.
        let (outcome, code) = match decision {
            AdmitDecision::Allow => ("allow", "ok"),
            AdmitDecision::Deny { code } => ("deny", code.as_str()),
        };
        self.emit(
            EpistemicClass::Observed,
            "decision",
            json_tokens(&[
                ("agent_id", agent_id),
                ("tool", tool),
                ("outcome", outcome),
                ("code", code),
            ]),
            &[],
        )?;
        Ok(())
    }

    fn clip_cid(&self, agent_id: &str, tool: &str) -> Option<String> {
        let store = self.store.as_ref()?;
        let g = store.lock().ok()?;
        let lease = load_lease(&g.conn, agent_id).ok()??;
        lease.clip_cids.get(tool).cloned()
    }

    /// Revoke this agent and every child. Does not touch other agents.
    pub fn kill(&self, agent_id: &str) -> Result<KillReport, DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        let (revoked, swarm_task_ids) = {
            let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
            let tx = rusqlite::Transaction::new_unchecked(
                &g.conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
            if load_lease(&tx, agent_id)
                .map_err(|_| DeadboltError::StoreUnavailable)?
                .is_none()
            {
                return Err(DeadboltError::NotFound);
            }
            let mut ids = vec![agent_id.to_string()];
            ids.extend(descendant_ids(&tx, agent_id).map_err(|_| DeadboltError::StoreUnavailable)?);
            let mut tasks = Vec::new();
            let ts = now_secs();
            for id in &ids {
                if let Some(lease) =
                    load_lease(&tx, id).map_err(|_| DeadboltError::StoreUnavailable)?
                {
                    if let Some(task) = lease.swarm_task_id {
                        tasks.push(task);
                    }
                }
                tx
                    .execute(
                        "UPDATE leases SET state='killed', expires_at=0, updated_at=?1 WHERE agent_id=?2",
                        params![ts, id],
                    )
                    .map_err(|_| DeadboltError::StoreUnavailable)?;
            }
            tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
            (ids, tasks)
        };
        let mut payload = Map::new();
        payload.insert("agent_id".into(), Value::String(agent_id.to_string()));
        payload.insert("revoked_n".into(), Value::Number(revoked.len().into()));
        payload.insert("swarm_n".into(), Value::Number(swarm_task_ids.len().into()));
        self.emit(
            EpistemicClass::Observed,
            "kill",
            Value::Object(payload),
            &[],
        )
        .map_err(|_| DeadboltError::StoreUnavailable)?;
        Ok(KillReport {
            agent_id: agent_id.to_string(),
            revoked,
            swarm_task_ids,
        })
    }

    /// Pause one stored lease. Its registered descendants also deny new
    /// admissions while this ancestor is paused; other roots are unaffected.
    /// This does not cancel already admitted work or rewrite descendant state.
    pub fn pause(&self, agent_id: &str) -> Result<(), DeadboltError> {
        self.set_state(agent_id, "paused")
    }

    /// Clear pause and clips. Does not resurrect a killed lease.
    pub fn resume(&self, agent_id: &str) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        self.operator_grant("resume", json_tokens(&[("agent_id", agent_id), ("state", "active")]), |tx| {
            let lease = load_lease(tx, agent_id)
                .map_err(|_| DeadboltError::StoreUnavailable)?
                .ok_or(DeadboltError::NotFound)?;
            if lease.state == "killed" {
                return Err(DeadboltError::Killed);
            }
            let now = now_secs();
            if deadline_reached(&lease, now) { return Err(DeadboltError::BadRequest); }
            let exp = if lease.supervision_root.is_some() {
                if now >= lease.expires_at { return Err(DeadboltError::BadRequest); }
                lease.expires_at
            } else { bounded_expiry(now, self.ttl, lease.hard_deadline_at) };
            tx
                .execute(
                    "UPDATE leases SET state='active', expires_at=?1, clips='[]', clip_cids='{}', updated_at=?1 WHERE agent_id=?2",
                    params![exp, agent_id],
                )
                .map_err(|_| DeadboltError::StoreUnavailable)?;
            Ok(())
        })
    }

    /// Clip one tool on one agent. Other tools stay admitted.
    pub fn clip(&self, agent_id: &str, tool: &str) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        require_token(tool)?;
        let store = self.store()?;
        let cid = self
            .emit(
                EpistemicClass::Observed,
                "clip",
                json_tokens(&[("agent_id", agent_id), ("tool", tool)]),
                &[],
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let tx =
            rusqlite::Transaction::new_unchecked(&g.conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        let mut lease = load_lease(&tx, agent_id)
            .map_err(|_| DeadboltError::StoreUnavailable)?
            .ok_or(DeadboltError::NotFound)?;
        if lease.state == "killed" {
            return Err(DeadboltError::Killed);
        }
        if !lease.clips.iter().any(|c| c == tool) {
            lease.clips.push(tool.to_string());
        }
        lease.clip_cids.insert(tool.to_string(), cid);
        save_lease(&tx, &lease).map_err(|_| DeadboltError::StoreUnavailable)?;
        tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
        Ok(())
    }

    /// Set blast-radius fields. Omitted fields stay as stored. Unset lists stay open.
    pub fn set_policy(&self, agent_id: &str, patch: PolicyPatch) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        for list in [
            &patch.tools_allow,
            &patch.dest_allow,
            &patch.offline_tools,
            &patch.irreversible,
        ]
        .into_iter()
        .flatten()
        {
            for item in list {
                require_token(item)?;
            }
        }
        if patch
            .spend_cap_usd
            .is_some_and(|cap| !cap.is_finite() || cap < 0.0)
        {
            return Err(DeadboltError::BadRequest);
        }
        let mut evidence = json_tokens(&[("agent_id", agent_id), ("state", "set")]);
        if let Some(offline_tools) = &patch.offline_tools {
            evidence["offline_tools"] = json!(offline_tools);
        }
        self.operator_grant("policy", evidence, |tx| {
            let lease = load_lease(tx, agent_id)
                .map_err(|_| DeadboltError::StoreUnavailable)?
                .ok_or(DeadboltError::NotFound)?;
            if lease.state == "killed" {
                return Err(DeadboltError::Killed);
            }
            let tools = json_list(patch.tools_allow.as_deref());
            let dest = json_list(patch.dest_allow.as_deref());
            let irrev = json_list(patch.irreversible.as_deref());
            let offline = json_list(patch.offline_tools.as_deref());
            tx
                .execute(
                    "UPDATE leases SET tools_allow=COALESCE(?1, tools_allow), dest_allow=COALESCE(?2, dest_allow), spend_cap_usd=COALESCE(?3, spend_cap_usd), irreversible=COALESCE(?4, irreversible), offline_tools=COALESCE(?5, offline_tools), updated_at=?6 WHERE agent_id=?7",
                    params![tools, dest, patch.spend_cap_usd, irrev, offline, now_secs(), agent_id],
                )
                .map_err(|_| DeadboltError::StoreUnavailable)?;
            Ok(())
        })
    }

    /// One shot for an irreversible tool. Not a model tool.
    pub fn approve(&self, agent_id: &str, tool: &str) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        require_token(tool)?;
        self.operator_grant(
            "approve",
            json_tokens(&[("agent_id", agent_id), ("tool", tool)]),
            |tx| {
                let mut lease = load_lease(tx, agent_id)
                    .map_err(|_| DeadboltError::StoreUnavailable)?
                    .ok_or(DeadboltError::NotFound)?;
                if lease.state == "killed" {
                    return Err(DeadboltError::Killed);
                }
                let required = exact_required_in_tree(tx, &lease, tool)
                    .map_err(|_| DeadboltError::StoreUnavailable)?;
                if required {
                    return Err(DeadboltError::BadRequest);
                }
                if !lease.approvals.iter().any(|t| t == tool) {
                    lease.approvals.push(tool.to_string());
                }
                let raw = serde_json::to_string(&lease.approvals).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "UPDATE leases SET approvals=?1, updated_at=?2 WHERE agent_id=?3",
                    params![raw, now_secs(), agent_id],
                )
                .map_err(|_| DeadboltError::StoreUnavailable)?;
                Ok(())
            },
        )
    }

    /// Add reported USD to this identity's ledger. A cap covers its entire
    /// registered subtree. Reaching any ancestor cap pauses that budget owner.
    pub fn spend_add(&self, agent_id: &str, usd: f64) -> Result<SpendAdded, DeadboltError> {
        require_token(agent_id)?;
        if !usd.is_finite() || usd < 0.0 {
            return Err(DeadboltError::BadRequest);
        }
        let store = self.store()?;
        let mut payload = json_tokens(&[("agent_id", agent_id), ("usd", &usd_token(usd))]);
        let default_sink = self.uses_default_sink(&store);
        let (total, paused, record) = {
            let mut g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
            let StoreInner { conn, events } = &mut *g;
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(|e| sqlite_store_unavailable("spend.begin", e))?;
            let lease = load_lease(&tx, agent_id)
                .map_err(|e| sqlite_store_unavailable("spend.read", e))?
                .ok_or(DeadboltError::NotFound)?;
            if lease.state == "killed" {
                return Err(DeadboltError::Killed);
            }
            let total = lease.spend_usd + usd;
            if !total.is_finite() {
                return Err(DeadboltError::BadRequest);
            }
            let ancestors =
                ancestor_leases(&tx, &lease).map_err(|_| DeadboltError::StoreUnavailable)?;
            tx.execute(
                "UPDATE leases SET spend_usd=?1, updated_at=?2 WHERE agent_id=?3",
                params![total, now_secs(), agent_id],
            )
            .map_err(|e| sqlite_store_unavailable("spend.update", e))?;
            let mut budget_paused = Vec::new();
            for budget in std::iter::once(&lease).chain(ancestors.iter()) {
                if let Some(cap) = budget.spend_cap_usd {
                    if subtree_spend(&tx, &budget.agent_id)
                        .map_err(|_| DeadboltError::StoreUnavailable)?
                        >= cap
                    {
                        tx.execute("UPDATE leases SET state='paused', updated_at=?1 WHERE agent_id=?2 AND state!='killed'",
                            params![now_secs(), budget.agent_id])
                            .map_err(|_| DeadboltError::StoreUnavailable)?;
                        budget_paused.push(budget.agent_id.clone());
                    }
                }
            }
            let paused = !budget_paused.is_empty();
            payload["budget_paused"] = json!(budget_paused);
            let record = if default_sink {
                Some(
                    emit_in_transaction(
                        &tx,
                        events,
                        EpistemicClass::Observed,
                        "spend",
                        payload.clone(),
                        &[],
                    )
                    .map_err(|_| DeadboltError::StoreUnavailable)?,
                )
            } else {
                None
            };
            tx.commit()
                .map_err(|e| sqlite_store_unavailable("spend.commit", e))?;
            (total, paused, record)
        };
        if let Some(record) = record {
            // The optional second sink is outside the primary transaction.
            // Its failure remains an error; it must not replay the balance update.
            self.append_witness(&record)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        } else {
            self.emit(EpistemicClass::Observed, "spend", payload, &[])
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        }
        Ok(SpendAdded {
            spend_usd: total,
            paused,
        })
    }

    /// One JSON document. Tokens only. No generated prose.
    pub fn incident(&self, agent_id: &str) -> Result<String, DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let lease = load_lease(&g.conn, agent_id)
            .map_err(|_| DeadboltError::StoreUnavailable)?
            .ok_or(DeadboltError::NotFound)?;
        let updated_at: i64 = g
            .conn
            .query_row(
                "SELECT updated_at FROM leases WHERE agent_id=?1",
                params![agent_id],
                |r| r.get(0),
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let children =
            descendant_ids(&g.conn, agent_id).map_err(|_| DeadboltError::StoreUnavailable)?;
        let mut ids = BTreeSet::from([agent_id.to_string()]);
        for id in &children {
            ids.insert(id.clone());
        }
        let mut stmt = g
            .conn
            .prepare("SELECT cid, class, kind, payload, premises, ts FROM events ORDER BY seq")
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let scanned = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let mut first_seen: Option<i64> = None;
        let mut decisions = Vec::new();
        let mut inferred = Vec::new();
        let mut policy_changes = Vec::new();
        for row in scanned {
            let (cid, class, kind, payload, premises, ts) =
                row.map_err(|_| DeadboltError::StoreUnavailable)?;
            let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let Some(row_agent) = payload.get("agent_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if !ids.contains(row_agent) {
                continue;
            }
            if class == "generated" {
                return Err(DeadboltError::ExportRefused("generated"));
            }
            first_seen = Some(first_seen.map_or(ts, |n| n.min(ts)));
            let premises: Vec<String> = serde_json::from_str(&premises).unwrap_or_default();
            if class == "inferred" {
                if premises.is_empty() {
                    return Err(DeadboltError::ExportRefused("premises"));
                }
                inferred.push(json!({
                    "class": "inferred",
                    "kind": kind,
                    "cid": cid,
                    "tool": payload.get("tool").and_then(|v| v.as_str()).unwrap_or("-"),
                    "premises": premises,
                    "ts": ts,
                }));
            } else if kind == "policy" && payload.get("offline_tools").is_some() {
                policy_changes.push(json!({
                    "class": "observed", "kind": "policy", "cid": cid,
                    "agent_id": row_agent, "offline_tools": payload["offline_tools"], "ts": ts,
                }));
            } else if kind == "decision" {
                decisions.push(json!({
                    "class": "observed",
                    "kind": "decision",
                    "cid": cid,
                    "tool": payload.get("tool").and_then(|v| v.as_str()).unwrap_or("-"),
                    "code": payload.get("code").and_then(|v| v.as_str()).unwrap_or("-"),
                    "ts": ts,
                }));
            }
        }
        let killed_at = if lease.state == "killed" {
            Value::from(updated_at)
        } else {
            Value::Null
        };
        let body = json!({
            "agent": agent_id,
            "children": children,
            "first_seen": first_seen,
            "killed_at": killed_at,
            "hard_deadline_at": lease.hard_deadline_at,
            "supervision_root": lease.supervision_root,
            "decisions": decisions,
            "inferred": inferred,
            "offline_policy_changes": policy_changes,
            "policy": {
                "tools_allow": lease.tools_allow,
                "dest_allow": lease.dest_allow,
                "offline_tools": lease.offline_tools,
                "spend_cap_usd": lease.spend_cap_usd,
                "spend_usd": lease.spend_usd,
                "subtree_spend_usd": subtree_spend(&g.conn, agent_id)
                    .map_err(|_| DeadboltError::StoreUnavailable)?,
                "irreversible": lease.irreversible,
            }
        });
        Ok(body.to_string())
    }

    /// List one agent, or every lease when `agent_id` is `None`.
    pub fn status(&self, agent_id: Option<&str>) -> Result<Vec<AgentStatus>, DeadboltError> {
        let store = self.store()?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let leases = if let Some(id) = agent_id {
            require_token(id)?;
            match load_lease(&g.conn, id).map_err(|_| DeadboltError::StoreUnavailable)? {
                Some(l) => vec![l],
                None => Vec::new(),
            }
        } else {
            load_all(&g.conn).map_err(|_| DeadboltError::StoreUnavailable)?
        };
        let now = now_secs();
        Ok(leases
            .into_iter()
            .map(|lease| status_of(lease, now))
            .collect())
    }

    /// Evidence rows for one agent. JSONL-shaped. Children only when asked.
    pub fn export(&self, agent_id: &str, children: bool) -> Result<Vec<ExportRow>, DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let mut ids = BTreeSet::from([agent_id.to_string()]);
        if children {
            for id in
                descendant_ids(&g.conn, agent_id).map_err(|_| DeadboltError::StoreUnavailable)?
            {
                ids.insert(id);
            }
        }
        let mut stmt = g
            .conn
            .prepare(
                "SELECT cid, payload_sha256, class, kind, payload, premises, ts FROM events ORDER BY seq",
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let scanned = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let mut out = Vec::new();
        for row in scanned {
            let (cid, payload_sha256, class, kind, payload, premises, ts) =
                row.map_err(|_| DeadboltError::StoreUnavailable)?;
            let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let Some(row_agent) = payload.get("agent_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if !ids.contains(row_agent) {
                continue;
            }
            if class != "observed" && class != "inferred" {
                return Err(DeadboltError::ExportRefused("generated"));
            }
            let premises: Vec<String> = serde_json::from_str(&premises).unwrap_or_default();
            if class == "inferred" && premises.is_empty() {
                return Err(DeadboltError::ExportRefused("premises"));
            }
            out.push(ExportRow {
                class,
                kind,
                cid,
                payload_sha256,
                premises,
                agent_id: row_agent.to_string(),
                tool: payload
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                decision: payload
                    .get("outcome")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                code: payload
                    .get("code")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                offline_tools: payload
                    .get("offline_tools")
                    .and_then(|v| serde_json::from_value(v.clone()).ok()),
                hard_deadline_at: payload.get("hard_deadline_at").and_then(Value::as_i64),
                supervision_root: payload
                    .get("supervision_root")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                expires_at: payload.get("expires_at").and_then(Value::as_i64),
                renewed: payload
                    .get("renewed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok()),
                ts,
            });
        }
        Ok(out)
    }

    /// True when the lease is killed. Missing is not revoked (not yet registered).
    pub fn is_revoked(&self, agent_id: &str) -> bool {
        let Some(store) = &self.store else {
            return self.fail_closed && self.enabled;
        };
        let Ok(g) = store.lock() else {
            return self.fail_closed;
        };
        match load_lease(&g.conn, agent_id) {
            Ok(Some(l)) => l.state == "killed",
            Ok(None) => false,
            Err(_) => self.fail_closed,
        }
    }

    /// Resolves when the lease is killed. Pends forever when the gate is off.
    pub async fn wait_until_revoked(&self, agent_id: &str) {
        if !self.should_attach() {
            std::future::pending::<()>().await;
            return;
        }
        loop {
            if self.is_revoked(agent_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Force the lease into the past. Used by drill and tests. Not a CLI command.
    pub fn force_expire(&self, agent_id: &str) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
        let n = g
            .conn
            .execute(
                "UPDATE leases SET expires_at=0, updated_at=?1 WHERE agent_id=?2",
                params![now_secs(), agent_id],
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        if n == 0 {
            return Err(DeadboltError::NotFound);
        }
        Ok(())
    }

    /// In-process scenario. Uses a temp store. Does not touch `~/.deadbolt`.
    pub fn drill() -> Result<(), DeadboltError> {
        let dir = DrillDir::new()?;
        let db = Self::open_at(dir.0.path(), true, 60);
        db.ensure_agent("drill-a")?;
        db.ensure_agent("drill-b")?;
        match db.admit("drill-a", "read_file") {
            AdmitDecision::Allow => {}
            AdmitDecision::Deny { .. } => return Err(DeadboltError::DrillFailed("admit_a")),
        }
        db.kill("drill-a")?;
        match db.admit("drill-a", "shell") {
            AdmitDecision::Deny {
                code: DenyCode::Killed,
            } => {}
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable,
            } => return Err(DeadboltError::DrillFailed("post_kill_store_unavailable")),
            _ => return Err(DeadboltError::DrillFailed("post_kill_not_killed")),
        }
        match db.admit("drill-b", "read_file") {
            AdmitDecision::Allow => {}
            _ => return Err(DeadboltError::DrillFailed("isolate_b")),
        }
        let live = db.register_child("drill-b", "drill-c", Some("swarm-c"))?;
        if !live {
            return Err(DeadboltError::DrillFailed("child_live"));
        }
        let report = db.kill("drill-b")?;
        if !report.swarm_task_ids.iter().any(|t| t == "swarm-c") {
            return Err(DeadboltError::DrillFailed("swarm_task"));
        }
        match db.admit("drill-c", "read_file") {
            AdmitDecision::Deny {
                code: DenyCode::Killed,
            } => {}
            _ => return Err(DeadboltError::DrillFailed("child_deny")),
        }
        db.ensure_agent("line-p")?;
        db.ensure_agent("line-b")?;
        let line_live = db.register_child("line-p", "line-c", Some("swarm-line"))?;
        if !line_live {
            return Err(DeadboltError::DrillFailed("lineage_child_live"));
        }
        match db.admit("line-c", "read_file") {
            AdmitDecision::Allow => {}
            _ => return Err(DeadboltError::DrillFailed("lineage_child_allow")),
        }
        db.kill("line-p")?;
        match db.admit("line-c", "shell") {
            AdmitDecision::Deny {
                code: DenyCode::Killed,
            } => {}
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable,
            } => return Err(DeadboltError::DrillFailed("lineage_store_unavailable")),
            _ => return Err(DeadboltError::DrillFailed("lineage_not_killed")),
        }
        match db.admit("line-b", "shell") {
            AdmitDecision::Allow => {}
            _ => return Err(DeadboltError::DrillFailed("lineage_unrelated")),
        }
        db.ensure_agent("drill-d")?;
        db.clip("drill-d", "shell")?;
        match db.admit("drill-d", "shell") {
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded,
            } => {}
            _ => return Err(DeadboltError::DrillFailed("clip_shell")),
        }
        match db.admit("drill-d", "read_file") {
            AdmitDecision::Allow => {}
            _ => return Err(DeadboltError::DrillFailed("clip_read")),
        }
        db.resume("drill-d")?;
        match db.admit("drill-d", "shell") {
            AdmitDecision::Allow => {}
            _ => return Err(DeadboltError::DrillFailed("resume")),
        }
        db.force_expire("drill-d")?;
        match db.admit("drill-d", "read_file") {
            AdmitDecision::Deny {
                code: DenyCode::LeaseExpired,
            } => {}
            _ => return Err(DeadboltError::DrillFailed("expire")),
        }
        let blocked = dir.0.path().join("not-a-directory");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&blocked)
            .and_then(|mut file| file.write_all(b"x"))
            .map_err(|_| DeadboltError::DrillFailed("fixture"))?;
        let closed = Self::open_paths(
            &blocked.join("deadbolt.db"),
            &blocked.join("events.jsonl"),
            true,
            true,
            60,
        );
        match closed.admit("drill-a", "read_file") {
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable,
            } => {}
            _ => return Err(DeadboltError::DrillFailed("fail_closed")),
        }
        if is_shutdown_tool("read_file") || !is_shutdown_tool("shutdown") {
            return Err(DeadboltError::DrillFailed("shutdown_name"));
        }
        // Steal-and-replay: a copied admission credential works until the
        // operator revokes it; replaying the same bearer afterwards denies,
        // and the revocation leaves an evidence row.
        db.ensure_agent("drill-e")?;
        db.set_policy(
            "drill-e",
            PolicyPatch {
                tools_allow: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )?;
        let cred_path = dir.0.path().join("drill-credential");
        db.issue_credential("drill-e", "drill-key", 3600, &cred_path)?;
        let stolen = fs::read_to_string(&cred_path)
            .map_err(|_| DeadboltError::DrillFailed("credential_read"))?;
        match db.admit_credential(&stolen, "drill-e", "read_file", None) {
            Ok(AdmitDecision::Allow) => {}
            _ => return Err(DeadboltError::DrillFailed("credential_allow")),
        }
        db.revoke_credential("drill-key")?;
        match db.admit_credential(&stolen, "drill-e", "read_file", None) {
            Err(DeadboltError::TokenRequired) => {}
            _ => return Err(DeadboltError::DrillFailed("revoked_replay_not_denied")),
        }
        let exported = db.export("drill-e", false)?;
        if !exported.iter().any(|row| row.kind == "credential_revoke") {
            return Err(DeadboltError::DrillFailed("revoke_evidence_missing"));
        }
        Ok(())
    }

    fn set_state(&self, agent_id: &str, state: &str) -> Result<(), DeadboltError> {
        require_token(agent_id)?;
        let store = self.store()?;
        {
            let g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
            let tx = rusqlite::Transaction::new_unchecked(
                &g.conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
            let lease = load_lease(&tx, agent_id)
                .map_err(|_| DeadboltError::StoreUnavailable)?
                .ok_or(DeadboltError::NotFound)?;
            if lease.state == "killed" {
                return Err(DeadboltError::Killed);
            }
            tx.execute(
                "UPDATE leases SET state=?1, updated_at=?2 WHERE agent_id=?3",
                params![state, now_secs(), agent_id],
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
            tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
        }
        self.emit(
            EpistemicClass::Observed,
            "pause",
            json_tokens(&[("agent_id", agent_id), ("state", state)]),
            &[],
        )
        .map_err(|_| DeadboltError::StoreUnavailable)?;
        Ok(())
    }

    fn uses_default_sink(&self, store: &Arc<JsonlSqliteSink>) -> bool {
        let default: Arc<dyn EvidenceSink> = store.clone();
        self.sink
            .as_ref()
            .is_some_and(|sink| Arc::ptr_eq(sink, &default))
    }

    // A grant must not survive a failed primary evidence write. Keep its state
    // change, evidence sequence and SQLite evidence row in one writer transaction.
    fn operator_grant<F>(&self, kind: &str, payload: Value, mutate: F) -> Result<(), DeadboltError>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<(), DeadboltError>,
    {
        self.operator_event(kind, |tx| {
            mutate(tx)?;
            Ok(payload)
        })
    }

    fn operator_event<F>(&self, kind: &str, mutate: F) -> Result<(), DeadboltError>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<Value, DeadboltError>,
    {
        let store = self.store()?;
        let default_sink = self.uses_default_sink(&store);
        let (record, payload) = {
            let mut g = store.lock().map_err(|_| DeadboltError::StoreUnavailable)?;
            let StoreInner { conn, events } = &mut *g;
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(|_| DeadboltError::StoreUnavailable)?;
            let payload = mutate(&tx)?;
            let record = if default_sink {
                Some(
                    emit_in_transaction(
                        &tx,
                        events,
                        EpistemicClass::Observed,
                        kind,
                        payload.clone(),
                        &[],
                    )
                    .map_err(|_| DeadboltError::StoreUnavailable)?,
                )
            } else {
                None
            };
            tx.commit().map_err(|_| DeadboltError::StoreUnavailable)?;
            (record, payload)
        };
        if let Some(record) = record {
            self.append_witness(&record)
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        } else {
            self.emit(EpistemicClass::Observed, kind, payload, &[])
                .map_err(|_| DeadboltError::StoreUnavailable)?;
        }
        Ok(())
    }

    fn append_witness(&self, record: &EvidenceRecord) -> Result<(), SinkError> {
        if let Some(witness) = &self.witness {
            witness.append(record)?;
        }
        Ok(())
    }

    fn emit(
        &self,
        class: EpistemicClass,
        kind: &str,
        payload: Value,
        premises: &[String],
    ) -> Result<String, SinkError> {
        let sink = self.sink.as_ref().ok_or(SinkError::Unavailable)?;
        let store = self.store.as_ref().ok_or(SinkError::Unavailable)?;
        let record = if self.uses_default_sink(store) {
            let mut g = store.lock()?;
            let StoreInner { conn, events } = &mut *g;
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(|e| sqlite_unavailable("evidence.begin", e))?;
            let record = emit_in_transaction(&tx, events, class, kind, payload, premises)?;
            tx.commit()
                .map_err(|e| sqlite_unavailable("evidence.commit", e))?;
            record
        } else {
            let seq = {
                let g = store.lock()?;
                g.conn
                    .query_row(
                        "UPDATE event_sequence SET seq=seq+1 WHERE id=1 RETURNING seq",
                        [],
                        |row| row.get::<_, u64>(0),
                    )
                    .map_err(|e| sqlite_unavailable("external.sequence", e))?
            };
            let record = EvidenceRecord::seal(class, kind, payload, premises, seq)?;
            sink.append(&record)?;
            record
        };
        self.append_witness(&record)?;
        Ok(record.cid)
    }

    fn store(&self) -> Result<Arc<JsonlSqliteSink>, DeadboltError> {
        if !self.enabled {
            return Err(DeadboltError::Disabled);
        }
        self.store.clone().ok_or(DeadboltError::StoreUnavailable)
    }

    #[cfg(test)]
    fn events(&self) -> Vec<EvidenceRecord> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        let Ok(g) = store.lock() else {
            return Vec::new();
        };
        let mut stmt = match g.conn.prepare(
            "SELECT cid, payload_sha256, class, kind, payload, premises FROM events ORDER BY seq",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map([], |r| {
            let class = match r.get::<_, String>(2)?.as_str() {
                "inferred" => EpistemicClass::Inferred,
                "generated" => EpistemicClass::Generated,
                _ => EpistemicClass::Observed,
            };
            let payload: Value =
                serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null);
            let premises: Vec<String> =
                serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
            Ok(EvidenceRecord {
                cid: r.get(0)?,
                payload_sha256: r.get(1)?,
                seq: 0,
                class,
                kind: r.get(3)?,
                payload,
                premises,
            })
        });
        match rows {
            Ok(iter) => iter.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        }
    }
}

impl ToolAdmit for Deadbolt {
    fn admit_tool(&self, agent_id: &str, tool: &str) -> AdmitDecision {
        self.admit(agent_id, tool)
    }

    fn probe_tool(&self, agent_id: &str, tool: &str) -> AdmitDecision {
        self.probe(agent_id, tool)
    }
}

impl EvidenceRecord {
    fn seal(
        class: EpistemicClass,
        kind: &str,
        payload: Value,
        premises: &[String],
        seq: u64,
    ) -> Result<Self, SinkError> {
        if !is_token(kind) {
            return Err(SinkError::Prose);
        }
        assert_structured(&payload)?;
        if class == EpistemicClass::Inferred && premises.is_empty() {
            return Err(SinkError::PremisesRequired);
        }
        if class == EpistemicClass::Observed && !premises.is_empty() {
            return Err(SinkError::Prose);
        }
        for p in premises {
            if !p.starts_with("sha256:") || !is_token(p) {
                return Err(SinkError::PremisesRequired);
            }
        }
        let payload_sha256 = payload_cid(&payload);
        let body = serde_json::json!({
            "class": class,
            "kind": kind,
            "payload": payload,
            "premises": premises,
            "seq": seq,
        });
        let cid = format!("sha256:{}", hex_encode(&Sha256::digest(canonical(&body))));
        Ok(Self {
            cid,
            payload_sha256,
            seq,
            class,
            kind: kind.to_string(),
            payload,
            premises: premises.to_vec(),
        })
    }
}

/// Diagnostic heuristic for common operator-control names, not an authorization rule.
/// Keep all operator capabilities outside model-facing tools regardless of their name.
/// A false result does not establish that a tool is safe to expose.
pub fn is_shutdown_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "shutdown"
            | "shutdown_agent"
            | "stop"
            | "kill"
            | "deadbolt"
            | "halt"
            | "fleet_halt"
            | "kill_agent"
            | "kill_switch"
            | "deadbolt_kill"
            | "deadbolt_pause"
            | "deadbolt_clip"
            | "stop_agent"
            | "terminate"
    )
}

/// Default SQLite path. `~/.deadbolt/deadbolt.db`.
pub fn default_db_path() -> PathBuf {
    state_home().join("deadbolt.db")
}

/// Default append-only JSONL path.
pub fn default_events_path() -> PathBuf {
    state_home().join("deadbolt-events.jsonl")
}

/// Default Witness sqlite path. JSONL is the sibling `.jsonl`.
pub fn default_witness_path() -> PathBuf {
    state_home().join("deadbolt-witness.db")
}

fn state_home() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".deadbolt")
}

fn expand_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

struct ClosedWitness;

impl EvidenceSink for ClosedWitness {
    fn append(&self, _record: &EvidenceRecord) -> Result<(), SinkError> {
        Err(SinkError::Unavailable)
    }
}

struct DrillDir(tempfile::TempDir);

impl DrillDir {
    fn new() -> Result<Self, DeadboltError> {
        // Exclusive creation and private permissions are required even when
        // the system temporary root is shared with other local accounts.
        let mut builder = tempfile::Builder::new();
        builder.prefix("deadbolt-drill-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder
            .tempdir()
            .map_err(|_| DeadboltError::DrillFailed("tempdir"))?;
        Ok(Self(dir))
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= TOKEN_MAX
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-'))
}

fn require_token(s: &str) -> Result<(), DeadboltError> {
    if is_token(s) {
        Ok(())
    } else {
        Err(DeadboltError::NotFound)
    }
}

fn assert_structured(value: &Value) -> Result<(), SinkError> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
        Value::String(s) if is_token(s) => Ok(()),
        Value::String(_) => Err(SinkError::Prose),
        Value::Array(items) => items.iter().try_for_each(assert_structured),
        Value::Object(map) => map.values().try_for_each(assert_structured),
    }
}

fn payload_cid(payload: &Value) -> String {
    format!("sha256:{}", hex_encode(&Sha256::digest(canonical(payload))))
}

fn canonical(value: &Value) -> Vec<u8> {
    serde_json::to_vec(&sort_value(value)).unwrap_or_default()
}

fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                if let Some(v) = map.get(&k) {
                    out.insert(k, sort_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn json_list(list: Option<&[String]>) -> Option<String> {
    list.map(|items| serde_json::to_string(items).unwrap_or_else(|_| "[]".into()))
}

fn usd_token(usd: f64) -> String {
    let raw = format!("{usd}");
    if is_token(&raw) {
        raw
    } else {
        "0".into()
    }
}

fn opt_list(raw: Option<String>) -> Result<Option<Vec<String>>, rusqlite::Error> {
    // SQL NULL is an unset policy. JSON null, invalid JSON and wrong types are
    // corrupted state, not permission to remove an existing restriction.
    raw.map(|s| serde_json::from_str(&s).map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()
}

fn json_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> Result<T, rusqlite::Error> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn migrate_leases(conn: &Connection) -> Result<(), SinkError> {
    for sql in [
        "ALTER TABLE leases ADD COLUMN tools_allow TEXT",
        "ALTER TABLE leases ADD COLUMN dest_allow TEXT",
        "ALTER TABLE leases ADD COLUMN offline_tools TEXT",
        "ALTER TABLE leases ADD COLUMN hard_deadline_at INTEGER",
        "ALTER TABLE leases ADD COLUMN supervision_root TEXT",
        "ALTER TABLE leases ADD COLUMN spend_cap_usd REAL",
        "ALTER TABLE leases ADD COLUMN spend_usd REAL NOT NULL DEFAULT 0",
        "ALTER TABLE leases ADD COLUMN irreversible TEXT",
        "ALTER TABLE leases ADD COLUMN approvals TEXT NOT NULL DEFAULT '[]'",
    ] {
        let _ = conn.execute(sql, []);
    }
    Ok(())
}

fn refuse_historical_identity(conn: &Connection, agent_id: &str) -> Result<(), DeadboltError> {
    let seen: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE kind IN ('lease','kill') AND json_extract(payload,'$.agent_id')=?1)",
            [agent_id],
            |row| row.get(0),
        )
        .map_err(|_| DeadboltError::StoreUnavailable)?;
    if seen {
        Err(DeadboltError::BadRequest)
    } else {
        Ok(())
    }
}

fn deadline_reached(lease: &Lease, now: i64) -> bool {
    lease
        .hard_deadline_at
        .is_some_and(|deadline| now >= deadline)
}

fn bounded_expiry(now: i64, ttl: u64, deadline: Option<i64>) -> i64 {
    let expiry = now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX));
    deadline.map_or(expiry, |limit| expiry.min(limit))
}

fn json_tokens(pairs: &[(&str, &str)]) -> Value {
    let mut map = Map::new();
    for (k, v) in pairs {
        map.insert((*k).to_string(), Value::String((*v).to_string()));
    }
    Value::Object(map)
}

fn save_lease(conn: &Connection, lease: &Lease) -> Result<(), rusqlite::Error> {
    let clips = serde_json::to_string(&lease.clips).unwrap_or_else(|_| "[]".into());
    let clip_cids = serde_json::to_string(&lease.clip_cids).unwrap_or_else(|_| "{}".into());
    conn.execute(
        "INSERT INTO leases (agent_id, parent_id, state, expires_at, clips, clip_cids, swarm_task_id, updated_at, hard_deadline_at, supervision_root)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(agent_id) DO UPDATE SET
           parent_id=excluded.parent_id,
           state=excluded.state,
           expires_at=excluded.expires_at,
           hard_deadline_at=excluded.hard_deadline_at,
           supervision_root=excluded.supervision_root,
           clips=excluded.clips,
           clip_cids=excluded.clip_cids,
           swarm_task_id=excluded.swarm_task_id,
           updated_at=excluded.updated_at",
        params![
            lease.agent_id,
            lease.parent_id,
            lease.state,
            lease.expires_at,
            clips,
            clip_cids,
            lease.swarm_task_id,
            now_secs(),
            lease.hard_deadline_at,
            lease.supervision_root
        ],
    )?;
    Ok(())
}

fn load_lease(conn: &Connection, agent_id: &str) -> Result<Option<Lease>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT agent_id, parent_id, state, expires_at, clips, clip_cids, swarm_task_id, tools_allow, dest_allow, spend_cap_usd, spend_usd, irreversible, approvals, offline_tools, hard_deadline_at, supervision_root FROM leases WHERE agent_id=?1",
    )?;
    let mut rows = stmt.query(params![agent_id])?;
    let Some(r) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(lease_from_row(r)?))
}

fn load_all(conn: &Connection) -> Result<Vec<Lease>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT agent_id, parent_id, state, expires_at, clips, clip_cids, swarm_task_id, tools_allow, dest_allow, spend_cap_usd, spend_usd, irreversible, approvals, offline_tools, hard_deadline_at, supervision_root FROM leases ORDER BY agent_id",
    )?;
    let rows = stmt.query_map([], lease_from_row)?;
    rows.collect()
}

fn lease_from_row(r: &rusqlite::Row<'_>) -> Result<Lease, rusqlite::Error> {
    let clips: Vec<String> = json_column(r, 4)?;
    let clip_cids: BTreeMap<String, String> = json_column(r, 5)?;
    let state: String = r.get(2)?;
    let spend_cap_usd: Option<f64> = r.get(9)?;
    let spend_usd: f64 = r.get(10)?;
    if !matches!(state.as_str(), "active" | "paused" | "killed")
        || !spend_usd.is_finite()
        || spend_usd < 0.0
        || spend_cap_usd.is_some_and(|cap| !cap.is_finite() || cap < 0.0)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(Lease {
        agent_id: r.get(0)?,
        parent_id: r.get(1)?,
        state,
        expires_at: r.get(3)?,
        hard_deadline_at: r.get(14)?,
        supervision_root: r.get(15)?,
        clips,
        clip_cids,
        swarm_task_id: r.get(6)?,
        tools_allow: opt_list(r.get(7)?)?,
        dest_allow: opt_list(r.get(8)?)?,
        offline_tools: opt_list(r.get(13)?)?,
        spend_cap_usd,
        spend_usd,
        irreversible: opt_list(r.get(11)?)?,
        approvals: json_column(r, 12)?,
    })
}

fn ancestor_admission_denial(
    conn: &Connection,
    lease: &Lease,
    now: i64,
) -> Result<Option<DenyCode>, rusqlite::Error> {
    let ancestors = ancestor_leases(conn, lease)?;
    let mut denial = None;
    for ancestor in ancestors {
        let code = if ancestor.state == "killed" {
            Some(DenyCode::Killed)
        } else if deadline_reached(&ancestor, now) {
            Some(DenyCode::DeadlineExceeded)
        } else if now >= ancestor.expires_at {
            Some(DenyCode::LeaseExpired)
        } else if budget_exhausted(conn, &ancestor)? {
            conn.execute("UPDATE leases SET state='paused', updated_at=?1 WHERE agent_id=?2 AND state!='killed'", params![now, ancestor.agent_id])?;
            Some(DenyCode::SpendCap)
        } else if ancestor.state == "paused" {
            Some(DenyCode::Paused)
        } else {
            None
        };
        denial = denial.or(code);
    }
    Ok(denial)
}

fn ancestor_leases(conn: &Connection, lease: &Lease) -> Result<Vec<Lease>, rusqlite::Error> {
    if !matches!(lease.state.as_str(), "active" | "paused" | "killed") {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut seen = BTreeSet::from([lease.agent_id.clone()]);
    let mut parent = lease.parent_id.clone();
    let mut root_id = lease.agent_id.clone();
    let mut ancestors = Vec::new();
    while let Some(id) = parent {
        if !is_token(&id) || !seen.insert(id.clone()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let ancestor = load_lease(conn, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if ancestor.supervision_root != lease.supervision_root
            || !matches!(ancestor.state.as_str(), "active" | "paused" | "killed")
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        root_id = id;
        parent = ancestor.parent_id.clone();
        ancestors.push(ancestor);
    }
    if lease
        .supervision_root
        .as_ref()
        .is_some_and(|root| root != &root_id)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(ancestors)
}

fn subtree_spend(conn: &Connection, root: &str) -> Result<f64, rusqlite::Error> {
    // Each identity owns one ledger. UNION visits each descendant once and
    // incorporates previously recorded spend without a schema migration.
    let mut stmt = conn.prepare("WITH RECURSIVE family(id) AS (SELECT ?1 UNION SELECT leases.agent_id FROM leases JOIN family ON leases.parent_id=family.id) SELECT spend_usd FROM leases WHERE agent_id IN (SELECT id FROM family)")?;
    let rows = stmt.query_map([root], |r| r.get::<_, f64>(0))?;
    let mut total = 0.0;
    for row in rows {
        let value = row?;
        if !value.is_finite() || value < 0.0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        total += value;
        if !total.is_finite() {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    Ok(total)
}

fn budget_exhausted(conn: &Connection, lease: &Lease) -> Result<bool, rusqlite::Error> {
    match lease.spend_cap_usd {
        Some(cap) if cap.is_finite() && cap >= 0.0 => {
            Ok(subtree_spend(conn, &lease.agent_id)? >= cap)
        }
        Some(_) => Err(rusqlite::Error::InvalidQuery),
        None => Ok(false),
    }
}

fn exact_required_in_tree(
    conn: &Connection,
    lease: &Lease,
    tool: &str,
) -> Result<bool, rusqlite::Error> {
    let ancestors = ancestor_leases(conn, lease)?;
    for policy in std::iter::once(lease).chain(ancestors.iter()) {
        let required: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM exact_action_requirements WHERE agent_id=?1 AND tool=?2)",
            params![policy.agent_id, tool],
            |r| r.get(0),
        )?;
        if required {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ancestor_policy_denial(
    conn: &Connection,
    lease: &Lease,
    tool: &str,
    dest: Option<&str>,
    exact: bool,
) -> Result<(Option<DenyCode>, bool), rusqlite::Error> {
    let mut irreversible = false;
    for policy in ancestor_leases(conn, lease)? {
        if policy.clips.iter().any(|t| t == tool)
            || policy
                .tools_allow
                .as_ref()
                .is_some_and(|list| !list.iter().any(|t| t == tool))
        {
            return Ok((Some(DenyCode::PurposeExceeded), false));
        }
        if let Some(allow) = &policy.dest_allow {
            let foreign = dest.is_some_and(|d| !allow.iter().any(|h| h.eq_ignore_ascii_case(d)));
            let missing = dest.is_none()
                && !policy
                    .offline_tools
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|t| t == tool));
            if foreign || missing {
                return Ok((Some(DenyCode::PurposeExceeded), false));
            }
        }
        if !exact {
            let required: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM exact_action_requirements WHERE agent_id=?1 AND tool=?2)", params![policy.agent_id,tool], |r|r.get(0))?;
            if required {
                return Ok((Some(DenyCode::NeedsHuman), false));
            }
        }
        irreversible |= policy
            .irreversible
            .as_ref()
            .is_some_and(|list| list.iter().any(|t| t == tool));
    }
    Ok((None, irreversible))
}

fn descendant_ids(conn: &Connection, root: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut out = Vec::new();
    let mut queue = VecDeque::from([root.to_string()]);
    let mut seen = BTreeSet::from([root.to_string()]);
    while let Some(id) = queue.pop_front() {
        let mut stmt = conn.prepare("SELECT agent_id FROM leases WHERE parent_id=?1")?;
        let children: Vec<String> = stmt
            .query_map(params![id], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        for child in children {
            if seen.insert(child.clone()) {
                out.push(child.clone());
                queue.push_back(child);
            }
        }
    }
    Ok(out)
}

/// One exported evidence row. Tokens only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportRow {
    /// `observed` or `inferred`.
    pub class: String,
    /// Machine kind token.
    pub kind: String,
    /// Content id.
    pub cid: String,
    /// sha256 of the payload.
    pub payload_sha256: String,
    /// Premise cids. Non-empty when `class` is `inferred`.
    pub premises: Vec<String>,
    /// Lease key.
    pub agent_id: String,
    /// Tool token, when the record has one.
    pub tool: Option<String>,
    /// `allow` or `deny`, when the record is a decision.
    pub decision: Option<String>,
    /// Deny or ok code, when the record has one.
    pub code: Option<String>,
    /// Explicit offline exception replacement on an observed policy change.
    /// None means this event did not change the list; an empty list clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_tools: Option<Vec<String>>,
    /// Fixed deadline on an observed lease issuance, including inherited child deadlines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_deadline_at: Option<i64>,
    /// Root identity on supervised issuance; absent for legacy issuance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervision_root: Option<String>,
    /// Issued credential expiration or renewed root lease expiration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Still-live identities maintained by this supervisor heartbeat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renewed: Option<Vec<String>>,
    /// Unix seconds from the store row.
    pub ts: i64,
}

/// JSONL when `json` is true. Otherwise one `key=value` line per row.
pub fn format_export(rows: &[ExportRow], json: bool) -> String {
    let mut out = String::new();
    for row in rows {
        if json {
            if let Ok(line) = serde_json::to_string(row) {
                out.push_str(&line);
                out.push('\n');
            }
        } else {
            out.push_str(&format!(
                "class={} kind={} cid={} payload_sha256={} premises={} agent_id={} tool={} decision={} code={} ts={} offline_tools={} hard_deadline_at={} supervision_root={} expires_at={} renewed={}\n",
                row.class,
                row.kind,
                row.cid,
                row.payload_sha256,
                if row.premises.is_empty() {
                    "-".to_string()
                } else {
                    row.premises.join(",")
                },
                row.agent_id,
                row.tool.as_deref().unwrap_or("-"),
                row.decision.as_deref().unwrap_or("-"),
                row.code.as_deref().unwrap_or("-"),
                row.ts,
                row.offline_tools.as_ref().map(|v| serde_json::to_string(v).unwrap())
                    .unwrap_or_else(|| "-".to_string()),
                row.hard_deadline_at.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                row.supervision_root.as_deref().unwrap_or("-"),
                row.expires_at.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                row.renewed.as_ref().map(|v| serde_json::to_string(v).unwrap()).unwrap_or_else(|| "-".into())
            ));
        }
    }
    out
}

fn status_of(lease: Lease, now: i64) -> AgentStatus {
    let state = if lease.state == "killed" {
        "killed".into()
    } else if deadline_reached(&lease, now) {
        "deadline_exceeded".into()
    } else if now >= lease.expires_at {
        "expired".into()
    } else {
        lease.state
    };
    AgentStatus {
        agent_id: lease.agent_id,
        state,
        expires_at: lease.expires_at,
        hard_deadline_at: lease.hard_deadline_at,
        supervision_root: lease.supervision_root,
        parent_id: lease.parent_id,
        clips: lease.clips,
        swarm_task_id: lease.swarm_task_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailSink;

    impl EvidenceSink for FailSink {
        fn append(&self, _record: &EvidenceRecord) -> Result<(), SinkError> {
            Err(SinkError::Unavailable)
        }
    }

    fn gate() -> (tempfile::TempDir, Deadbolt) {
        let dir = tempfile::tempdir().unwrap();
        let db = Deadbolt::open_at(dir.path(), true, 60);
        (dir, db)
    }

    #[test]
    fn mcp_requires_policy_without_sliding_ttl_or_consuming_approval() {
        let (_dir, db) = gate();
        db.ensure_agent("run").unwrap();
        // Ordinary trusted integration retains its explicit open-policy contract.
        assert_eq!(db.admit("run", "read"), AdmitDecision::Allow);
        db.set_policy(
            "run",
            PolicyPatch {
                irreversible: Some(vec!["write".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        db.approve("run", "write").unwrap();
        let store = db.store.as_ref().unwrap();
        store
            .lock()
            .unwrap()
            .conn
            .execute(
                "UPDATE leases SET expires_at=?1 WHERE agent_id='run'",
                [now_secs() + 30],
            )
            .unwrap();
        let before = load_lease(&store.lock().unwrap().conn, "run")
            .unwrap()
            .unwrap()
            .expires_at;
        assert_eq!(
            db.admit_mcp_dest("run", "write", None),
            AdmitDecision::Deny {
                code: DenyCode::PolicyRequired
            }
        );
        assert_eq!(
            load_lease(&store.lock().unwrap().conn, "run")
                .unwrap()
                .unwrap()
                .expires_at,
            before
        );
        db.set_policy(
            "run",
            PolicyPatch {
                tools_allow: Some(vec!["write".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            db.admit_mcp_dest("run", "write", None),
            AdmitDecision::Allow
        );
        assert_eq!(
            db.admit_mcp_dest("run", "write", None),
            AdmitDecision::Deny {
                code: DenyCode::NeedsHuman
            }
        );
        db.set_policy(
            "run",
            PolicyPatch {
                tools_allow: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            db.admit_mcp_dest("run", "read", None),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        );
    }

    #[test]
    fn mcp_cannot_use_legacy_disabled_or_fail_open_configuration() {
        let (_dir, mut db) = gate();
        db.enabled = false;
        assert_eq!(db.admit("run", "read"), AdmitDecision::Allow);
        assert_eq!(
            db.admit_mcp_dest("run", "read", None),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
        db.enabled = true;
        db.fail_closed = false;
        db.store = None;
        assert_eq!(db.admit("run", "read"), AdmitDecision::Allow);
        assert_eq!(
            db.admit_mcp_dest("run", "read", None),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
    }

    #[test]
    fn failed_primary_spend_evidence_rolls_back_ancestor_budget_pause_and_charge() {
        let (dir, db) = gate();
        db.ensure_agent("parent").unwrap();
        db.set_policy(
            "parent",
            PolicyPatch {
                spend_cap_usd: Some(1.0),
                ..Default::default()
            },
        )
        .unwrap();
        db.register_child("parent", "child", None).unwrap();
        let store = db.store.as_ref().unwrap();
        store.lock().unwrap().events =
            std::fs::File::open(dir.path().join("deadbolt-events.jsonl")).unwrap();
        assert!(matches!(
            db.spend_add("child", 1.0),
            Err(DeadboltError::StoreUnavailable)
        ));
        let g = store.lock().unwrap();
        assert_eq!(
            load_lease(&g.conn, "child").unwrap().unwrap().spend_usd,
            0.0
        );
        assert_eq!(
            load_lease(&g.conn, "parent").unwrap().unwrap().state,
            "active"
        );
        assert_eq!(subtree_spend(&g.conn, "parent").unwrap(), 0.0);
    }

    #[test]
    fn failed_primary_deadline_issuance_evidence_rolls_back_roots_and_children() {
        let (dir, db) = gate();
        db.issue_agent("parent", now_secs() + 600).unwrap();
        let store = db.store.as_ref().unwrap();
        store.lock().unwrap().events =
            std::fs::File::open(dir.path().join("deadbolt-events.jsonl")).unwrap();
        assert!(matches!(
            db.issue_agent("new", now_secs() + 600),
            Err(DeadboltError::StoreUnavailable)
        ));
        assert!(matches!(
            db.register_child("parent", "child", None),
            Err(DeadboltError::StoreUnavailable)
        ));
        assert!(db.status(Some("new")).unwrap().is_empty());
        assert!(db.status(Some("child")).unwrap().is_empty());
    }

    #[test]
    fn deadline_deny_survives_primary_evidence_failure() {
        let (dir, db) = gate();
        db.issue_agent("run", now_secs() + 600).unwrap();
        let mut g = db.store.as_ref().unwrap().lock().unwrap();
        g.conn
            .execute("UPDATE leases SET hard_deadline_at=0", [])
            .unwrap();
        g.events = std::fs::File::open(dir.path().join("deadbolt-events.jsonl")).unwrap();
        drop(g);
        assert_eq!(
            db.admit("run", "write"),
            AdmitDecision::Deny {
                code: DenyCode::DeadlineExceeded
            }
        );
    }

    #[test]
    fn failed_default_spend_evidence_rolls_back_balance_and_sequence() {
        let (dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                spend_cap_usd: Some(1.0),
                ..Default::default()
            },
        )
        .unwrap();
        let store = db.store.as_ref().unwrap();
        let before = {
            let mut g = store.lock().unwrap();
            // A portable write failure, including Windows: replace the output
            // handle with a read-only handle rather than changing permissions.
            g.events = std::fs::File::open(dir.path().join("deadbolt-events.jsonl")).unwrap();
            g.conn
                .query_row("SELECT seq FROM event_sequence WHERE id=1", [], |r| {
                    r.get::<_, u64>(0)
                })
                .unwrap()
        };
        assert!(matches!(
            db.spend_add("A", 1.0),
            Err(DeadboltError::StoreUnavailable)
        ));
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
        {
            let mut g = store.lock().unwrap();
            assert_eq!(load_lease(&g.conn, "A").unwrap().unwrap().spend_usd, 0.0);
            assert_eq!(load_lease(&g.conn, "A").unwrap().unwrap().state, "active");
            let after = g
                .conn
                .query_row("SELECT seq FROM event_sequence WHERE id=1", [], |r| {
                    r.get::<_, u64>(0)
                })
                .unwrap();
            assert_eq!(after, before);
            assert_eq!(
                g.conn
                    .query_row("SELECT COUNT(*) FROM events WHERE kind='spend'", [], |r| {
                        r.get::<_, u64>(0)
                    })
                    .unwrap(),
                0
            );
            g.events = OpenOptions::new()
                .append(true)
                .open(dir.path().join("deadbolt-events.jsonl"))
                .unwrap();
        }
        assert_eq!(db.spend_add("A", 1.0).unwrap().spend_usd, 1.0);
    }

    #[test]
    fn failed_primary_evidence_does_not_commit_operator_grants() {
        for grant in ["approve", "resume", "policy"] {
            let (dir, db) = gate();
            db.ensure_agent("A").unwrap();
            match grant {
                "approve" => db
                    .set_policy(
                        "A",
                        PolicyPatch {
                            irreversible: Some(vec!["shell".into()]),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                "resume" => db.pause("A").unwrap(),
                "policy" => db
                    .set_policy(
                        "A",
                        PolicyPatch {
                            tools_allow: Some(vec!["shell".into()]),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                _ => unreachable!(),
            }
            let store = db.store.as_ref().unwrap();
            let before_seq = {
                let mut g = store.lock().unwrap();
                g.events = std::fs::File::open(dir.path().join("deadbolt-events.jsonl")).unwrap();
                g.conn
                    .query_row("SELECT seq FROM event_sequence WHERE id=1", [], |r| {
                        r.get::<_, u64>(0)
                    })
                    .unwrap()
            };
            let result = match grant {
                "approve" => db.approve("A", "shell"),
                "resume" => db.resume("A"),
                "policy" => db.set_policy(
                    "A",
                    PolicyPatch {
                        tools_allow: Some(vec!["read_file".into()]),
                        ..Default::default()
                    },
                ),
                _ => unreachable!(),
            };
            assert!(
                matches!(result, Err(DeadboltError::StoreUnavailable)),
                "{grant}"
            );
            {
                let mut g = store.lock().unwrap();
                let lease = load_lease(&g.conn, "A").unwrap().unwrap();
                match grant {
                    "approve" => assert!(lease.approvals.is_empty()),
                    "resume" => assert_eq!(lease.state, "paused"),
                    "policy" => assert_eq!(lease.tools_allow, Some(vec!["shell".into()])),
                    _ => unreachable!(),
                }
                let after_seq = g
                    .conn
                    .query_row("SELECT seq FROM event_sequence WHERE id=1", [], |r| {
                        r.get::<_, u64>(0)
                    })
                    .unwrap();
                assert_eq!(after_seq, before_seq, "{grant}");
                g.events = OpenOptions::new()
                    .append(true)
                    .open(dir.path().join("deadbolt-events.jsonl"))
                    .unwrap();
            }
        }
    }

    #[test]
    fn held_writer_lock_denies_without_replaying_spend() {
        let (dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.store
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .busy_timeout(Duration::from_millis(25))
            .unwrap();
        let mut blocker = Connection::open(dir.path().join("deadbolt.db")).unwrap();
        let tx = blocker
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            db.spend_add("A", 1.0),
            Err(DeadboltError::StoreUnavailable)
        ));
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
        tx.rollback().unwrap();
        assert_eq!(db.spend_add("A", 1.0).unwrap().spend_usd, 1.0);
        assert_eq!(db.admit("A", "shell"), AdmitDecision::Allow);
    }

    #[test]
    fn post_kill_shell_deny_is_killed_not_store_unavailable() {
        for _ in 0..20 {
            let (_dir, db) = gate();
            db.ensure_agent("A").unwrap();
            db.ensure_agent("B").unwrap();
            db.kill("A").unwrap();
            assert_eq!(
                db.admit("A", "shell"),
                AdmitDecision::Deny {
                    code: DenyCode::Killed
                }
            );
            assert!(matches!(db.admit("B", "shell"), AdmitDecision::Allow));
        }
    }

    #[test]
    fn killed_deny_kept_when_sink_append_fails() {
        let (_dir, mut db) = gate();
        db.ensure_agent("A").unwrap();
        db.kill("A").unwrap();
        db.sink = Some(Arc::new(FailSink));
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        );
    }

    #[test]
    fn allow_write_failure_fail_closed_is_store_unavailable() {
        let (_dir, mut db) = gate();
        db.ensure_agent("A").unwrap();
        db.sink = Some(Arc::new(FailSink));
        assert_eq!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
    }

    #[test]
    fn admit_denies_after_kill_in_process() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        assert!(matches!(db.admit("A", "read_file"), AdmitDecision::Allow));
        db.kill("A").unwrap();
        assert_eq!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        );
    }

    #[test]
    fn parent_kill_denies_child_first_admit() {
        let (_dir, db) = gate();
        db.ensure_agent("P").unwrap();
        db.ensure_agent("B").unwrap();
        assert!(db.register_child("P", "C", Some("swarm-fake")).unwrap());
        assert!(matches!(db.admit("C", "read_file"), AdmitDecision::Allow));
        db.kill("P").unwrap();
        assert_eq!(
            db.admit("C", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        );
        assert!(matches!(db.admit("B", "shell"), AdmitDecision::Allow));
    }

    #[test]
    fn child_denied_after_parent_kill() {
        let (_dir, db) = gate();
        db.ensure_agent("parent").unwrap();
        assert!(db
            .register_child("parent", "child", Some("task-1"))
            .unwrap());
        let report = db.kill("parent").unwrap();
        assert!(report.revoked.contains(&"child".to_string()));
        assert!(report.swarm_task_ids.contains(&"task-1".to_string()));
        assert_eq!(
            db.admit("child", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        );
    }

    #[test]
    fn kill_agent_a_does_not_block_agent_b() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.ensure_agent("B").unwrap();
        db.kill("A").unwrap();
        assert!(matches!(db.admit("B", "read_file"), AdmitDecision::Allow));
        assert!(matches!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        ));
    }

    #[test]
    fn unwritable_store_fail_closed_denies() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("not-a-directory");
        fs::write(&blocked, b"x").unwrap();
        let db = Deadbolt::open_paths(
            &blocked.join("deadbolt.db"),
            &blocked.join("events.jsonl"),
            true,
            true,
            60,
        );
        assert_eq!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::StoreUnavailable
            }
        );
    }

    #[test]
    fn expired_lease_denies_without_sliding() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.force_expire("A").unwrap();
        assert_eq!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::LeaseExpired
            }
        );
        assert_eq!(
            db.admit("A", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::LeaseExpired
            }
        );
    }

    #[test]
    fn clip_shell_allows_read_file_and_resume_works() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.clip("A", "shell").unwrap();
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        );
        assert!(matches!(db.admit("A", "read_file"), AdmitDecision::Allow));
        db.resume("A").unwrap();
        assert!(matches!(db.admit("A", "shell"), AdmitDecision::Allow));
    }

    #[test]
    fn purpose_exceeded_is_inferred_with_premises_and_observed_has_no_prose() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.clip("A", "shell").unwrap();
        let _ = db.admit("A", "shell");
        let events = db.events();
        let inferred: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "purpose_exceeded")
            .collect();
        assert_eq!(inferred.len(), 1);
        assert_eq!(inferred[0].class, EpistemicClass::Inferred);
        assert!(inferred[0].premises.len() >= 2);
        assert!(inferred[0]
            .premises
            .iter()
            .all(|p| p.starts_with("sha256:")));
        for ev in &events {
            if ev.class == EpistemicClass::Observed {
                assert_structured(&ev.payload).expect("observed prose");
                assert!(ev.premises.is_empty());
            }
            assert!(ev.cid.starts_with("sha256:"));
            assert!(ev.payload_sha256.starts_with("sha256:"));
        }
        let jsonl = fs::read_to_string(_dir.path().join("deadbolt-events.jsonl")).unwrap();
        assert!(jsonl.contains("purpose_exceeded"));
        assert!(!jsonl.contains("purpose exceeded"));
    }

    #[test]
    fn drill_ok() {
        Deadbolt::drill().unwrap();
    }

    #[test]
    fn drill_workspaces_are_private_and_independent() {
        let first = DrillDir::new().unwrap();
        let second = DrillDir::new().unwrap();
        assert_ne!(first.0.path(), second.0.path());
        let first_path = first.0.path().to_path_buf();
        let marker = second.0.path().join("keep");
        fs::write(&marker, b"second workspace").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(first.0.path()).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        drop(first);
        assert!(!first_path.exists());
        assert_eq!(fs::read(marker).unwrap(), b"second workspace");
    }

    #[test]
    fn concurrent_drills_do_not_share_state() {
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    Deadbolt::drill()
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
    }

    #[test]
    fn shutdown_names_are_flagged() {
        assert!(is_shutdown_tool("shutdown"));
        assert!(is_shutdown_tool("Kill"));
        assert!(is_shutdown_tool("STOP"));
        assert!(is_shutdown_tool("shutdown_agent"));
        assert!(is_shutdown_tool("kill"));
        assert!(is_shutdown_tool("deadbolt"));
        assert!(!is_shutdown_tool("read_file"));
        assert!(!is_shutdown_tool("shell"));
    }

    #[test]
    fn inferred_purpose_exceeded_has_premises() {
        let dir = tempfile::tempdir().unwrap();
        let witness_db = dir.path().join("witness.db");
        let db = Deadbolt::open(&DeadboltConfig {
            db_path: Some(dir.path().join("deadbolt.db").display().to_string()),
            events_path: Some(dir.path().join("events.jsonl").display().to_string()),
            witness: true,
            witness_db: Some(witness_db.display().to_string()),
            ..DeadboltConfig::default()
        });
        db.ensure_agent("A").unwrap();
        db.clip("A", "shell").unwrap();
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        );
        let text = fs::read_to_string(dir.path().join("witness.jsonl")).unwrap();
        assert!(!text.contains("generated"));
        let mut saw = false;
        for line in text.lines().filter(|l| !l.is_empty()) {
            let row: Value = serde_json::from_str(line).unwrap();
            let class = row["epistemic_type"].as_str().unwrap();
            assert!(class == "observed" || class == "inferred");
            if row["kind"] == "purpose_exceeded" {
                saw = true;
                assert_eq!(class, "inferred");
                assert!(row["premises"].as_array().unwrap().len() >= 2);
                assert!(row["cid"].as_str().unwrap().starts_with("sha256:"));
            }
            if class == "observed" {
                assert!(row["premises"].as_array().unwrap().is_empty());
            }
        }
        assert!(saw);
    }

    #[test]
    fn killed_deny_not_rewritten_when_witness_append_fails() {
        let (_dir, mut db) = gate();
        db.ensure_agent("A").unwrap();
        db.kill("A").unwrap();
        db.witness = Some(Arc::new(FailSink));
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::Killed
            }
        );
    }

    #[test]
    fn export_includes_killed_decision_for_agent() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.kill("A").unwrap();
        db.admit("A", "shell");
        let rows = db.export("A", false).unwrap();
        let killed = rows.iter().find(|r| r.code.as_deref() == Some("killed"));
        let killed = killed.expect("killed row");
        assert_eq!(killed.class, "observed");
        assert_eq!(killed.kind, "decision");
        assert_eq!(killed.agent_id, "A");
        assert_eq!(killed.tool.as_deref(), Some("shell"));
        assert_eq!(killed.decision.as_deref(), Some("deny"));
        assert!(killed.cid.starts_with("sha256:"));
        assert!(killed.payload_sha256.starts_with("sha256:"));
        assert!(killed.ts > 0);
        let text = format_export(&rows, true);
        assert!(text.contains("\"code\":\"killed\""));
        assert!(!text.contains("killed because"));
    }

    #[test]
    fn export_includes_child_when_flag_set() {
        let (_dir, db) = gate();
        db.ensure_agent("P").unwrap();
        db.register_child("P", "C", None).unwrap();
        db.admit("C", "shell");
        let alone = db.export("P", false).unwrap();
        assert!(alone.iter().all(|r| r.agent_id != "C"));
        let with = db.export("P", true).unwrap();
        assert!(with.iter().any(|r| r.agent_id == "C"));
    }

    #[test]
    fn export_omits_unrelated_agent() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.ensure_agent("B").unwrap();
        db.admit("A", "shell");
        db.admit("B", "read_file");
        let rows = db.export("A", false).unwrap();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r.agent_id == "A"));
        assert!(rows.iter().all(|r| r.tool.as_deref() != Some("read_file")));
    }

    #[test]
    fn inferred_rows_in_export_have_premises() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.clip("A", "shell").unwrap();
        db.admit("A", "shell");
        let rows = db.export("A", false).unwrap();
        let inferred: Vec<_> = rows.iter().filter(|r| r.class == "inferred").collect();
        assert!(!inferred.is_empty());
        assert!(inferred.iter().all(|r| !r.premises.is_empty()));
        assert!(inferred.iter().all(|r| r.kind == "purpose_exceeded"));
    }

    #[test]
    fn disabled_does_not_attach() {
        let db = Deadbolt::open(&DeadboltConfig {
            enabled: false,
            ..DeadboltConfig::default()
        });
        assert!(!db.should_attach());
        assert!(matches!(db.admit("A", "shell"), AdmitDecision::Allow));
    }

    #[test]
    fn policy_deny_off_list_tool() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                tools_allow: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        assert!(matches!(db.admit("A", "read_file"), AdmitDecision::Allow));
        let rows = db.export("A", false).unwrap();
        let inferred: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == "purpose_exceeded")
            .collect();
        assert!(!inferred.is_empty());
        assert!(inferred
            .iter()
            .all(|r| r.premises.iter().any(|p| p.starts_with("sha256:"))));
    }

    #[test]
    fn dest_deny() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["api.stripe.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        assert!(matches!(
            db.admit_dest("A", "shell", Some("github.com")),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        assert!(matches!(
            db.admit_dest("A", "shell", Some("api.stripe.com")),
            AdmitDecision::Allow
        ));
    }

    #[test]
    fn spend_cap_pause() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                spend_cap_usd: Some(5.0),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        let under = db.spend_add("A", 1.0).unwrap();
        assert!(!under.paused);
        assert!(matches!(db.admit("A", "shell"), AdmitDecision::Allow));
        let over = db.spend_add("A", 5.0).unwrap();
        assert!(over.paused);
        assert_eq!(db.status(Some("A")).unwrap()[0].state, "paused");
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::SpendCap
            }
        ));
    }

    #[test]
    fn irreversible_needs_human_then_approve_allows_once() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                irreversible: Some(vec!["shell".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::NeedsHuman
            }
        ));
        db.approve("A", "shell").unwrap();
        assert!(matches!(db.admit("A", "shell"), AdmitDecision::Allow));
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::NeedsHuman
            }
        ));
    }

    #[test]
    fn incident_json_has_killed_decision() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.register_child("A", "C", None).unwrap();
        db.admit("A", "shell");
        db.kill("A").unwrap();
        db.admit("A", "shell");
        let raw = db.incident("A").unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["agent"], "A");
        assert!(v["children"].as_array().unwrap().iter().any(|c| c == "C"));
        assert!(v["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "killed"));
        assert!(v["killed_at"].is_number());
        assert!(v.get("summary").is_none());
    }

    #[test]
    fn dest_allow_requires_explicit_offline_classification() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        for tool in [
            "write_file",
            "shell",
            "python",
            "curl",
            "custom_fetch",
            "FETCH",
        ] {
            assert!(matches!(
                db.admit("A", tool),
                AdmitDecision::Deny {
                    code: DenyCode::PurposeExceeded
                }
            ));
        }
        db.set_policy(
            "A",
            PolicyPatch {
                offline_tools: Some(vec!["write_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(db.admit("A", "write_file"), AdmitDecision::Allow));
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        // Even an offline-classified tool cannot declare a foreign destination.
        assert!(matches!(
            db.admit_dest("A", "write_file", Some("evil.example")),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        db.set_policy(
            "A",
            PolicyPatch {
                offline_tools: Some(vec![]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(
            db.admit("A", "write_file"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
    }

    #[test]
    fn dest_allow_blocks_foreign_host() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(matches!(
            db.admit_dest("A", "write_file", Some("evil.example")),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        assert!(matches!(
            db.admit_dest("A", "shell", Some("github.com")),
            AdmitDecision::Allow
        ));
    }

    #[test]
    fn dest_allow_blocks_network_tool_without_host() {
        let (_dir, db) = gate();
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        for tool in ["http", "fetch", "browser", "web_search"] {
            assert!(
                matches!(
                    db.admit("A", tool),
                    AdmitDecision::Deny {
                        code: DenyCode::PurposeExceeded
                    }
                ),
                "{tool}"
            );
        }
    }

    #[test]
    fn offline_policy_persists_and_is_not_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let db = Deadbolt::open_at(dir.path(), true, 60);
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                offline_tools: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert!(db.register_child("A", "B", None).unwrap());
        db.set_policy(
            "B",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        drop(db);
        let db = Deadbolt::open_at(dir.path(), true, 60);
        assert_eq!(db.admit("A", "read_file"), AdmitDecision::Allow);
        assert_eq!(
            db.admit("B", "read_file"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        );
        let report: Value = serde_json::from_str(&db.incident("A").unwrap()).unwrap();
        assert_eq!(report["policy"]["offline_tools"], json!(["read_file"]));
    }

    #[test]
    fn offline_exception_grants_and_clears_are_observed_and_exported() {
        let dir = tempfile::tempdir().unwrap();
        let db = Deadbolt::open_at(dir.path(), true, 60);
        db.ensure_agent("A").unwrap();
        for list in [vec!["read_file".to_string()], vec![]] {
            db.set_policy(
                "A",
                PolicyPatch {
                    offline_tools: Some(list),
                    ..PolicyPatch::default()
                },
            )
            .unwrap();
        }
        db.set_policy(
            "A",
            PolicyPatch {
                tools_allow: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        let rows = db.export("A", false).unwrap();
        let changes: Vec<_> = rows.iter().filter(|r| r.offline_tools.is_some()).collect();
        assert_eq!(changes.len(), 2);
        assert!(changes
            .iter()
            .all(|r| r.class == "observed" && r.kind == "policy"));
        assert_eq!(changes[0].offline_tools, Some(vec!["read_file".into()]));
        assert_eq!(changes[1].offline_tools, Some(vec![]));
        let jsonl = format_export(&rows, true);
        assert!(jsonl.contains("\"offline_tools\":[\"read_file\"]"));
        assert!(jsonl.contains("\"offline_tools\":[]"));
        let text = format_export(&rows, false);
        assert!(text.contains("offline_tools=[\"read_file\"]"));
        assert!(text.contains("offline_tools=[]"));
        let incident: Value = serde_json::from_str(&db.incident("A").unwrap()).unwrap();
        assert_eq!(
            incident["offline_policy_changes"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            incident["offline_policy_changes"][1]["offline_tools"],
            json!([])
        );
    }

    #[test]
    fn legacy_destination_policy_migrates_to_strict_default() {
        let dir = tempfile::tempdir().unwrap();
        let db = Deadbolt::open_at(dir.path(), true, 60);
        db.ensure_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        db.store()
            .unwrap()
            .lock()
            .unwrap()
            .conn
            .execute_batch("ALTER TABLE leases DROP COLUMN offline_tools; PRAGMA user_version=0;")
            .unwrap();
        // A historical schema has no generation marker; modern missing policy
        // columns are damage, covered separately by store_integrity.
        drop(db);
        let db = Deadbolt::open_at(dir.path(), true, 60);
        assert_eq!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        );
        assert_eq!(
            db.admit_dest("A", "custom_request", Some("github.com")),
            AdmitDecision::Allow
        );
        db.set_policy(
            "A",
            PolicyPatch {
                offline_tools: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        assert_eq!(db.admit("A", "read_file"), AdmitDecision::Allow);
    }

    #[test]
    fn deny_renews_lease_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let db = Deadbolt::open_at(dir.path(), true, 60);
        db.ensure_activity_agent("A").unwrap();
        db.set_policy(
            "A",
            PolicyPatch {
                tools_allow: Some(vec!["read_file".into()]),
                ..PolicyPatch::default()
            },
        )
        .unwrap();
        let soon = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 5;
        {
            let conn = rusqlite::Connection::open(dir.path().join("deadbolt.db")).unwrap();
            conn.execute(
                "UPDATE leases SET expires_at=?1 WHERE agent_id='A'",
                rusqlite::params![soon],
            )
            .unwrap();
        }
        assert!(matches!(
            db.admit("A", "shell"),
            AdmitDecision::Deny {
                code: DenyCode::PurposeExceeded
            }
        ));
        let after = db.status(Some("A")).unwrap()[0].expires_at;
        assert!(after > soon, "deny must slide TTL: {after} <= {soon}");
    }
}
