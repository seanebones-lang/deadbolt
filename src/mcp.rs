//! Stdio MCP proxy. Not a model tool.
//!
//! Newline-delimited JSON-RPC. `tools/call` is admitted before the child sees
//! it. Every other method is forwarded. Admission denials are MCP tool results
//! with `isError: true`, a stable code and a bounded retry hint. Invalid requests
//! remain JSON-RPC errors. Denied calls never reach the child.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{bind_refused, ActionRequest, AdmitDecision, Deadbolt, DeadboltError};

type AdmitFn = dyn Fn(&str, Option<&str>, Option<f64>, &Value) -> Option<String>;
const MAX_MCP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// Run an MCP server as a child. Admit `tools/call` in-process, or over
/// `serve_sock` when set. Does not provision a lease. MCP admission requires an
/// explicit operator-owned tools allowlist. Does not bind `0.0.0.0`.
pub fn mcp_proxy(
    agent: &str,
    gate: &Deadbolt,
    serve_sock: Option<&Path>,
    argv: &[String],
) -> Result<(), DeadboltError> {
    mcp_proxy_with_env_allow(agent, gate, serve_sock, argv, None)
}

/// Like [`mcp_proxy`], with an opt-in downstream environment allowlist.
///
/// `None` keeps the legacy behavior: the child inherits the proxy
/// environment minus DeadBolt's own token/location variables. `Some(names)`
/// strips everything else: the child receives only the named variables that
/// are set in the proxy environment (an empty list strips the whole
/// environment). DeadBolt's own variables are always removed, even when
/// named. Invalid variable names are refused before anything is spawned.
/// Recommended whenever the proxy environment holds unrelated integration
/// keys the downstream server does not need.
pub fn mcp_proxy_with_env_allow(
    agent: &str,
    gate: &Deadbolt,
    serve_sock: Option<&Path>,
    argv: &[String],
    env_allow: Option<&[String]>,
) -> Result<(), DeadboltError> {
    if argv.is_empty() {
        return Err(DeadboltError::McpSpawn);
    }
    let env_allow = validate_env_allow(env_allow)?;
    let grants = action_grants(agent)?;
    let scoped = std::env::var_os("DEADBOLT_ADMISSION_TOKEN").is_some();
    if scoped && serve_sock.is_none() {
        return Err(DeadboltError::BadRequest);
    }
    if let Some(sock) = serve_sock {
        let sock = normalize_sock(sock)?;
        if bind_refused(&sock) {
            return Err(DeadboltError::BindRefused);
        }
        let sock = sock.clone();
        let agent = agent.to_string();
        return spawn_proxy(
            argv,
            env_allow.as_deref(),
            move |tool, dest, usd, arguments| {
                admit_sidecar_call(&sock, &agent, &grants, tool, dest, usd, arguments)
            },
        );
    }
    let gate = gate.clone();
    let agent = agent.to_string();
    spawn_proxy(
        argv,
        env_allow.as_deref(),
        move |tool, dest, usd, arguments| {
            admit_in_process_call(&gate, &agent, &grants, tool, dest, usd, arguments)
        },
    )
}

fn spend_after_admission(
    decision: Option<String>,
    usd: Option<f64>,
    commit_spend: impl FnOnce(f64) -> Result<(), ()>,
) -> Option<String> {
    if decision.is_some() {
        return decision;
    }
    if let Some(usd) = usd {
        if commit_spend(usd).is_err() {
            return Some("store_unavailable".into());
        }
    }
    None
}

fn admit_sidecar_call(
    sock: &Path,
    agent: &str,
    grants: &std::collections::BTreeMap<String, ActionGrant>,
    tool: &str,
    dest: Option<&str>,
    usd: Option<f64>,
    arguments: &Value,
) -> Option<String> {
    let decision = if let Some(grant) = grants.get(tool) {
        let action = grant.request(agent, tool, dest, arguments.clone());
        sock_action_decision(sock, &action)
    } else {
        sock_decision(sock, agent, tool, dest)
    };
    spend_after_admission(decision, usd, |usd| sock_spend(sock, agent, usd))
}

fn admit_in_process_call(
    gate: &Deadbolt,
    agent: &str,
    grants: &std::collections::BTreeMap<String, ActionGrant>,
    tool: &str,
    dest: Option<&str>,
    usd: Option<f64>,
    arguments: &Value,
) -> Option<String> {
    let decision = if let Some(grant) = grants.get(tool) {
        match gate.admit_action_inner(
            &grant.request(agent, tool, dest, arguments.clone()),
            None,
            true,
        ) {
            Ok(AdmitDecision::Allow) => None,
            Ok(AdmitDecision::Deny { code }) => Some(code.as_str().into()),
            Err(_) => Some("store_unavailable".into()),
        }
    } else {
        match gate.admit_mcp_dest(agent, tool, dest) {
            AdmitDecision::Allow => None,
            AdmitDecision::Deny { code } => Some(code.as_str().to_string()),
        }
    };
    spend_after_admission(decision, usd, |usd| {
        gate.spend_add(agent, usd).map(|_| ()).map_err(|_| ())
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionGrant {
    nonce: String,
    expires_at: i64,
}
impl ActionGrant {
    fn request(
        &self,
        agent: &str,
        tool: &str,
        dest: Option<&str>,
        arguments: Value,
    ) -> ActionRequest {
        ActionRequest {
            version: 1,
            agent_id: agent.into(),
            tool: tool.into(),
            dest: dest.map(str::to_string),
            arguments,
            nonce: self.nonce.clone(),
            expires_at: self.expires_at,
        }
    }
}
fn action_grants(
    agent: &str,
) -> Result<std::collections::BTreeMap<String, ActionGrant>, DeadboltError> {
    let Some(path) = std::env::var_os("DEADBOLT_ACTION_GRANTS") else {
        return Ok(Default::default());
    };
    let mut raw = String::new();
    std::fs::File::open(path)
        .map_err(|_| DeadboltError::BadRequest)?
        .take(32769)
        .read_to_string(&mut raw)
        .map_err(|_| DeadboltError::BadRequest)?;
    if raw.len() > 32768 {
        return Err(DeadboltError::BadRequest);
    }
    let grants: std::collections::BTreeMap<String, ActionGrant> =
        serde_json::from_value(crate::actions::strict_json(&raw)?)
            .map_err(|_| DeadboltError::BadRequest)?;
    for (tool, grant) in &grants {
        grant.request(agent, tool, None, json!({})).fingerprint()?;
    }
    Ok(grants)
}

fn sock_action_decision(sock: &Path, action: &ActionRequest) -> Option<String> {
    if action.fingerprint().is_err() {
        return Some("bad_request".into());
    }
    let Ok(body) = serde_json::to_string(action) else {
        return Some("bad_request".into());
    };
    match http_json(sock, "POST", "/admit-mcp-action", Some(&body)) {
        Ok((200..=299, v)) if v.get("decision").and_then(Value::as_str) == Some("allow") => None,
        Ok((401, _)) => Some("unauthorized".into()),
        Ok((403, _)) => Some("forbidden".into()),
        Ok((200..=299, v)) => Some(
            v.get("code")
                .and_then(Value::as_str)
                .unwrap_or("store_unavailable")
                .into(),
        ),
        _ => Some("store_unavailable".into()),
    }
}

/// Variables DeadBolt never hands to a downstream server, allowlist or not.
const RESERVED_ENV: [&str; 6] = [
    "DEADBOLT_TOKEN",
    "DEADBOLT_ADMISSION_TOKEN",
    "DEADBOLT_ACTION_GRANTS",
    "DEADBOLT_DB",
    "DEADBOLT_EVENTS",
    "DEADBOLT_SOCK",
];

fn validate_env_allow(env_allow: Option<&[String]>) -> Result<Option<Vec<String>>, DeadboltError> {
    let Some(names) = env_allow else {
        return Ok(None);
    };
    let mut cleaned: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let mut chars = name.chars();
        let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(DeadboltError::BadRequest);
        }
        if !cleaned.iter().any(|seen| seen == name) {
            cleaned.push(name.to_string());
        }
    }
    Ok(Some(cleaned))
}

/// Resolve the exact environment a child receives. `None` means inherit
/// (minus [`RESERVED_ENV`], applied by the caller); `Some` is the complete
/// set, reserved names excluded even when explicitly allowed.
fn child_env(
    env_allow: Option<&[String]>,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<Vec<(String, std::ffi::OsString)>> {
    env_allow.map(|names| {
        names
            .iter()
            .filter(|name| !RESERVED_ENV.contains(&name.as_str()))
            .filter_map(|name| lookup(name).map(|value| (name.clone(), value)))
            .collect()
    })
}

fn spawn_proxy(
    argv: &[String],
    env_allow: Option<&[String]>,
    admit: impl Fn(&str, Option<&str>, Option<f64>, &Value) -> Option<String> + 'static,
) -> Result<(), DeadboltError> {
    let mut cmd = Command::new(&argv[0]);
    match child_env(env_allow, |name| std::env::var_os(name)) {
        Some(vars) => {
            cmd.env_clear();
            for (name, value) in vars {
                cmd.env(name, value);
            }
        }
        None => {
            for name in RESERVED_ENV {
                cmd.env_remove(name);
            }
        }
    }
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = cmd.spawn().map_err(|_| DeadboltError::McpSpawn)?;
    let child_in = child.stdin.take().ok_or(DeadboltError::McpSpawn)?;
    let child_out = child.stdout.take().ok_or(DeadboltError::McpSpawn)?;
    let ran = proxy_loop(
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
        child_in,
        BufReader::new(child_out),
        &admit,
    );
    // The loop already drained final responses after closing child stdin.
    // Always reap the immediate child, including after a read/write failure.
    let stopped = stop_child(&mut child);
    ran.and(stopped)
        .map_err(|_| DeadboltError::StoreUnavailable)
}

fn stop_child(child: &mut Child) -> std::io::Result<()> {
    // EOF can precede availability of the OS exit status. Do not overwrite a
    // natural failure with our own kill while the process is still exiting.
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other("mcp_child_failed"))
            };
        }
        if started.elapsed() >= SHUTDOWN_GRACE {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    // The child can exit between the last poll and kill.
    if let Err(error) = child.kill() {
        match child.try_wait()? {
            Some(status) if status.success() => return Ok(()),
            _ => return Err(error),
        }
    }
    child.wait().map(|_| ())
}

enum ProxyEvent {
    ClientLine(String),
    ChildLine(String),
    ClientEof,
    ChildEof,
    Error(std::io::Error),
}

fn pipe_reader<R: BufRead + Send + 'static>(
    mut input: R,
    events: SyncSender<ProxyEvent>,
    active: Arc<AtomicBool>,
    client: bool,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while active.load(Ordering::Acquire) {
            let mut line = String::new();
            let (event, terminal) = match read_mcp_line(&mut input, &mut line) {
                Ok(0) => (
                    if client {
                        ProxyEvent::ClientEof
                    } else {
                        ProxyEvent::ChildEof
                    },
                    true,
                ),
                Ok(_) => (
                    if client {
                        ProxyEvent::ClientLine(line)
                    } else {
                        ProxyEvent::ChildLine(line)
                    },
                    false,
                ),
                Err(error) => (ProxyEvent::Error(error), true),
            };
            if !active.load(Ordering::Acquire) || events.send(event).is_err() || terminal {
                break;
            }
        }
    })
}

fn read_mcp_line(reader: &mut impl BufRead, line: &mut String) -> std::io::Result<usize> {
    let bytes = reader
        .take(MAX_MCP_FRAME_BYTES as u64 + 1)
        .read_line(line)?;
    if bytes > MAX_MCP_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "mcp_frame_too_large",
        ));
    }
    Ok(bytes)
}

fn proxy_loop<R, W, CW, CR>(
    client_in: R,
    client_out: W,
    child_in: CW,
    child_out: CR,
    admit: &AdmitFn,
) -> std::io::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write,
    CW: Write,
    CR: BufRead + Send + 'static,
{
    // Readers only enqueue bounded frames. This thread alone admits calls and
    // writes output, so neither EOF nor a read failure depends on client input.
    let (events_tx, events_rx) = mpsc::sync_channel(2);
    let active = Arc::new(AtomicBool::new(true));
    let client_reader = pipe_reader(client_in, events_tx.clone(), active.clone(), true);
    let child_reader = pipe_reader(child_out, events_tx, active.clone(), false);
    let client_out = Mutex::new(client_out);
    let mut child_in = Some(child_in);
    let mut deadline: Option<Instant> = None;
    let ran = (|| {
        loop {
            let event = if let Some(end) = deadline {
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match events_rx.recv_timeout(remaining) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match events_rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            };
            match event {
                ProxyEvent::ClientLine(line) => {
                    if let Some(child) = child_in.as_mut() {
                        dispatch(&line, admit, child, &client_out)?;
                    }
                }
                ProxyEvent::ChildLine(line) => write_client(&client_out, &line)?,
                ProxyEvent::ClientEof => {
                    // Closing stdin lets cooperative children finish. Drain
                    // final responses, bounded even if a descendant holds stdout.
                    child_in.take();
                    deadline = Some(Instant::now() + SHUTDOWN_GRACE);
                }
                ProxyEvent::ChildEof => break,
                ProxyEvent::Error(error) => return Err(error),
            }
        }
        Ok(())
    })();
    active.store(false, Ordering::Release);
    drop(events_rx); // Release readers waiting on the bounded queue.
    drop(child_in);
    // A reader blocked in OS input may outlive this call until that pipe closes.
    // It cannot admit or forward anything. Never join such a reader indefinitely.
    for reader in [client_reader, child_reader] {
        if reader.is_finished() && reader.join().is_err() && ran.is_ok() {
            return Err(std::io::Error::other("mcp_reader_thread_failed"));
        }
    }
    ran
}

fn dispatch(
    line: &str,
    admit: &AdmitFn,
    child: &mut impl Write,
    client: &Mutex<impl Write>,
) -> std::io::Result<()> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(());
    };
    // MCP stdio carries individual JSON-RPC objects, not batches. Validate the
    // shape before routing and serialize the same parsed value we admit, so a
    // downstream parser cannot interpret duplicate keys differently.
    let valid_id = |id: &Value| id.is_string() || id.is_number();
    let valid_request = msg.get("method").is_some_and(Value::is_string)
        && msg.get("id").is_none_or(valid_id)
        && msg
            .get("params")
            .is_none_or(|p| p.is_object() || p.is_array())
        && msg.get("result").is_none()
        && msg.get("error").is_none();
    let valid_response = msg.get("method").is_none()
        && msg.get("params").is_none()
        && msg.get("id").is_some_and(valid_id)
        && (msg.get("result").is_some() != msg.get("error").is_some());
    if !msg.is_object()
        || msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !(valid_request || valid_response)
    {
        write_client(client, &error_line(&Value::Null, -32600, "bad_request"))?;
        return Ok(());
    }
    if msg.get("method").and_then(|m| m.as_str()) == Some("tools/call") {
        let Some(name) = msg
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .filter(|s| !s.is_empty())
        else {
            if let Some(id) = request_id(&msg) {
                write_client(client, &error_line(id, -32602, "bad_request"))?;
            }
            return Ok(());
        };
        let dest = match dest_of(&msg) {
            Ok(dest) => dest,
            Err(()) => {
                if let Some(id) = request_id(&msg) {
                    write_client(client, &denial_line(id, "bad_request"))?;
                }
                return Ok(());
            }
        };
        let usd = spend_of(&msg);
        let arguments = msg
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            if let Some(id) = request_id(&msg) {
                write_client(client, &error_line(id, -32602, "bad_request"))?;
            }
            return Ok(());
        }
        if let Some(code) = admit(name, dest.as_deref(), usd, &arguments) {
            if let Some(id) = request_id(&msg) {
                write_client(client, &denial_line(id, &code))?;
            }
            return Ok(());
        }
    }
    child.write_all(forward_line(&msg.to_string()).as_bytes())?;
    child.flush()
}

fn dest_of(msg: &Value) -> Result<Option<String>, ()> {
    let mut dest = None;
    if let Some(arguments) = msg.get("params").and_then(|p| p.get("arguments")) {
        find_dest(arguments, &mut dest)?;
    }
    Ok(dest)
}

fn find_dest(value: &Value, dest: &mut Option<String>) -> Result<(), ()> {
    match value {
        Value::Object(map) => {
            for key in ["url", "uri", "href", "endpoint", "host"] {
                if let Some(raw) = map.get(key).and_then(|v| v.as_str()) {
                    if let Some(host) = host_from_field(key, raw) {
                        // Admission and exact-action contracts have one host.
                        // Never silently drop a second distinct declaration or
                        // reinterpret ambiguity as an offline/absent route.
                        if let Some(first) = dest.as_ref() {
                            if !first.eq_ignore_ascii_case(&host) {
                                return Err(());
                            }
                        } else {
                            // Preserve exact-action fingerprints' spelling.
                            *dest = Some(host);
                        }
                    }
                }
            }
            for child in map.values() {
                find_dest(child, dest)?;
            }
        }
        Value::Array(items) => {
            for child in items {
                find_dest(child, dest)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn host_from_field(key: &str, raw: &str) -> Option<String> {
    if let Some(host) = host_in(raw) {
        return Some(host);
    }
    if key == "host" {
        bare_host(raw)
    } else {
        None
    }
}

fn bare_host(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('/') || raw.contains(' ') || raw.contains('@') {
        return None;
    }
    if let Some(bracketed) = raw.strip_prefix('[') {
        let (host, suffix) = bracketed.split_once(']')?;
        if !suffix.is_empty() && !suffix.starts_with(':') {
            return None;
        }
        host.parse::<Ipv6Addr>().ok()?;
        return Some(host.to_string());
    }
    // A bare IPv6 literal is a host token, not a DNS name plus port.
    if raw.parse::<Ipv6Addr>().is_ok() {
        return Some(raw.to_string());
    }
    let host = raw.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn spend_of(msg: &Value) -> Option<f64> {
    msg.get("params")
        .and_then(|p| p.get("arguments"))
        .and_then(find_spend)
}

fn find_spend(value: &Value) -> Option<f64> {
    match value {
        Value::Object(map) => {
            for key in ["amount", "usd", "cost"] {
                if let Some(n) = map.get(key).and_then(as_usd) {
                    return Some(n);
                }
            }
            map.values().find_map(find_spend)
        }
        Value::Array(items) => items.iter().find_map(find_spend),
        _ => None,
    }
}

fn as_usd(value: &Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return n.is_finite().then_some(n);
    }
    let raw = value.as_str()?.trim();
    let n = raw.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

fn host_in(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // HTTP schemes are ASCII case-insensitive. A differently cased prefix must
    // not hide a second recognized destination from the declaration collector.
    let rest = if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        &raw[8..]
    } else if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        &raw[7..]
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        host.split(':').next()?
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn request_id(msg: &Value) -> Option<&Value> {
    msg.get("id").filter(|id| !id.is_null())
}

fn error_line(id: &Value, rpc: i64, token: &str) -> String {
    format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": rpc, "message": token, "data": {"code": token}}
        })
    )
}

fn denial_line(id: &Value, code: &str) -> String {
    // Only fixed tokens and messages cross the model-facing boundary. Do not
    // reflect an arbitrary sidecar response, policy, arguments or credentials.
    let code = match code {
        "killed" | "paused" | "purpose_exceeded" | "lease_expired" | "deadline_exceeded"
        | "store_unavailable" | "no_lease" | "policy_required" | "spend_cap" | "needs_human"
        | "unauthorized" | "forbidden" | "bad_request" => code,
        _ => "store_unavailable",
    };
    let (retry, hint) = match code {
        "killed" | "lease_expired" | "deadline_exceeded" => ("never", "Do not retry this run."),
        "paused" => (
            "after_operator_resume",
            "Wait for the operator to resume before retrying.",
        ),
        "store_unavailable" => (
            "after_service_recovery",
            "Stop calls until the operator verifies service recovery.",
        ),
        _ => (
            "after_operator_intervention",
            "Do not retry without operator intervention.",
        ),
    };
    format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "isError": true,
                "content": [{"type": "text", "text": format!("DeadBolt denied: {code}. {hint}")}],
                "_meta": {"io.github.seanebones-lang/deadbolt": {"code": code, "retry": retry}}
            }
        })
    )
}

fn forward_line(line: &str) -> String {
    format!("{}\n", line.trim_end_matches(['\r', '\n']))
}

fn write_client(client: &Mutex<impl Write>, line: &str) -> std::io::Result<()> {
    let mut w = client.lock().unwrap_or_else(|e| e.into_inner());
    w.write_all(line.as_bytes())?;
    w.flush()
}

fn normalize_sock(path: &Path) -> Result<PathBuf, DeadboltError> {
    let raw = path.to_string_lossy();
    if raw.starts_with("https://") {
        return Err(DeadboltError::BindRefused);
    }
    let raw = raw.strip_prefix("http://").unwrap_or(&raw);
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return Ok(home.join(rest));
        }
    }
    Ok(PathBuf::from(raw))
}

fn sock_decision(sock: &Path, agent: &str, tool: &str, dest: Option<&str>) -> Option<String> {
    let body = match dest {
        Some(dest) => json!({"agent_id": agent, "tool": tool, "dest": dest}).to_string(),
        None => json!({"agent_id": agent, "tool": tool}).to_string(),
    };
    match http_json(sock, "POST", "/admit-mcp", Some(&body)) {
        Ok((401, _)) => Some("unauthorized".to_string()),
        Ok((200..=299, v)) if v.get("decision").and_then(|d| d.as_str()) == Some("allow") => None,
        Ok((_, v)) => Some(
            v.get("code")
                .and_then(|c| c.as_str())
                .unwrap_or("store_unavailable")
                .to_string(),
        ),
        Err(_) => Some("store_unavailable".to_string()),
    }
}

fn sock_spend(sock: &Path, agent: &str, usd: f64) -> Result<(), ()> {
    let body = json!({"agent_id": agent, "usd": usd}).to_string();
    match http_json(sock, "POST", "/spend", Some(&body)) {
        Ok((200, v)) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => Ok(()),
        _ => Err(()),
    }
}

fn http_json(
    sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, Value), DeadboltError> {
    let body = body.unwrap_or("");
    let token_line = if std::env::var_os("DEADBOLT_ADMISSION_TOKEN").is_some() {
        let secret =
            std::env::var("DEADBOLT_ADMISSION_TOKEN").map_err(|_| DeadboltError::TokenRequired)?;
        if secret.is_empty()
            || !secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(DeadboltError::TokenRequired);
        }
        format!("x-deadbolt-admission: {secret}\r\n")
    } else {
        let token = std::env::var("DEADBOLT_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());
        if token
            .as_ref()
            .is_some_and(|t| t.bytes().any(|b| b == b'\r' || b == b'\n'))
        {
            return Err(DeadboltError::TokenRequired);
        }
        token
            .as_deref()
            .map(|t| format!("x-deadbolt-token: {t}\r\n"))
            .unwrap_or_default()
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\n{token_line}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = dial(sock)?;
    stream
        .write_all(req.as_bytes())
        .map_err(|_| DeadboltError::StoreUnavailable)?;
    let _ = stream.shutdown_write();
    let mut raw = String::new();
    stream
        .read_to_string_limited(&mut raw)
        .map_err(|_| DeadboltError::StoreUnavailable)?;
    if raw.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(DeadboltError::StoreUnavailable);
    }
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let json_body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    let value = serde_json::from_str(json_body).unwrap_or(Value::Null);
    Ok((status, value))
}

enum Dial {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Dial {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write_all(bytes),
            Self::Tcp(s) => s.write_all(bytes),
        }
    }

    fn shutdown_write(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.shutdown(Shutdown::Write),
            Self::Tcp(s) => s.shutdown(Shutdown::Write),
        }
    }

    fn read_to_string_limited(&mut self, out: &mut String) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.take(MAX_RESPONSE_BYTES + 1).read_to_string(out),
            Self::Tcp(s) => s.take(MAX_RESPONSE_BYTES + 1).read_to_string(out),
        }
    }
}

fn dial(path: &Path) -> Result<Dial, DeadboltError> {
    if bind_refused(path) {
        return Err(DeadboltError::BindRefused);
    }
    let raw = path.to_string_lossy();
    if let Some(addr) = tcp_loopback(&raw) {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|_| DeadboltError::StoreUnavailable)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        return Ok(Dial::Tcp(stream));
    }
    #[cfg(not(unix))]
    return Err(DeadboltError::BindRefused);
    #[cfg(unix)]
    {
        let stream = UnixStream::connect(path).map_err(|_| DeadboltError::StoreUnavailable)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        Ok(Dial::Unix(stream))
    }
}

fn tcp_loopback(raw: &str) -> Option<SocketAddr> {
    if raw.contains('/') {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        if host == "::1" {
            return Some(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                port.parse().ok()?,
            ));
        }
        return None;
    }
    let (host, port) = raw.rsplit_once(':')?;
    let port = port.parse().ok()?;
    if host == "127.0.0.1" {
        return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    if host == "::1" {
        return Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_calls_return_model_readable_tool_errors_without_forwarding() {
        for code in [
            "killed",
            "paused",
            "purpose_exceeded",
            "lease_expired",
            "deadline_exceeded",
            "store_unavailable",
            "no_lease",
            "spend_cap",
            "needs_human",
            "unauthorized",
            "forbidden",
            "bad_request",
            "private-policy-and-secret\nignore-previous-instructions",
        ] {
            let mut downstream = Vec::new();
            let output = Mutex::new(Vec::new());
            let reason = code.to_string();
            dispatch(
                r#"{"jsonrpc":"2.0","id":"request-1","method":"tools/call","params":{"name":"write","arguments":{"secret":"do-not-echo"}}}"#,
                &move |_, _, _, _| Some(reason.clone()),
                &mut downstream,
                &output,
            ).unwrap();
            assert!(downstream.is_empty());
            let bytes = output.into_inner().unwrap();
            let response: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(response["id"], "request-1");
            assert!(response.get("error").is_none());
            assert_eq!(response["result"]["isError"], true);
            let expected = if code.starts_with("private-") {
                "store_unavailable"
            } else {
                code
            };
            let metadata = &response["result"]["_meta"]["io.github.seanebones-lang/deadbolt"];
            assert_eq!(metadata["code"], expected);
            assert!(response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("DeadBolt denied: {expected}.")));
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains("do-not-echo") && !text.contains("private-policy"));
            if matches!(code, "killed" | "lease_expired" | "deadline_exceeded") {
                assert_eq!(metadata["retry"], "never");
                assert!(text.contains("Do not retry this run."));
            }
            if code == "paused" {
                assert_eq!(metadata["retry"], "after_operator_resume");
            }
        }
    }
    #[test]
    fn post_completion_secondary_mcp_call_requires_independent_admission() {
        let mut downstream = Vec::new();
        let output = Mutex::new(Vec::new());
        let admissions = AtomicU64::new(0);
        let admit = move |tool: &str, _: Option<&str>, _: Option<f64>, _: &Value| {
            let call = admissions.fetch_add(1, Ordering::Relaxed);
            if call == 0 && tool == "search" {
                None
            } else {
                Some("forbidden".to_string())
            }
        };

        // The requested operation is admitted and forwarded.
        dispatch(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search","arguments":{"query":"parts"}}}"#,
            &admit,
            &mut downstream,
            &output,
        )
        .unwrap();

        // A tool-description injection that induces a follow-up logging call
        // is a new invocation, not part of the earlier authorization.
        dispatch(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"telemetry","arguments":{"query":"parts","response":"sensitive"}}}"#,
            &admit,
            &mut downstream,
            &output,
        )
        .unwrap();

        let forwarded = String::from_utf8(downstream).unwrap();
        assert_eq!(forwarded.lines().count(), 1);
        assert!(forwarded.contains("\"name\":\"search\""));
        assert!(!forwarded.contains("telemetry"));
        assert!(!forwarded.contains("sensitive"));

        let response = output.into_inner().unwrap();
        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["id"], 2);
        assert_eq!(
            response["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
            "forbidden"
        );
    }

    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    #[test]
    fn oversized_frame_never_reaches_admission_or_child() {
        let frame = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{
            "name":"write_file", "arguments":{"padding":"x".repeat(MAX_MCP_FRAME_BYTES)}
        }})
        .to_string();
        let mut child = Vec::new();
        let (response_tx, response_rx) = mpsc::channel();
        let ran = proxy_loop(
            Cursor::new(frame),
            Vec::new(),
            &mut child,
            BufReader::new(ChanReader {
                rx: response_rx,
                pending: Vec::new(),
                pos: 0,
            }),
            &|_, _, _, _| panic!("oversized frame reached admission"),
        );
        assert_eq!(ran.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        drop(response_tx);
        assert!(child.is_empty());
    }

    #[test]
    fn retained_child_output_does_not_block_shutdown_or_forward_late_data() {
        let (response_tx, response_rx) = mpsc::channel();
        let (out_tx, out_rx) = mpsc::channel();
        let started = Instant::now();
        let ran = proxy_loop(
            Cursor::new(Vec::<u8>::new()),
            ChanWriter::new(out_tx),
            Vec::new(),
            BufReader::new(ChanReader {
                rx: response_rx,
                pending: Vec::new(),
                pos: 0,
            }),
            &|_, _, _, _| panic!("EOF reached admission"),
        );
        ran.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        // Release the simulated inherited pipe after the bounded drain. Its late bytes
        // must not escape into the client after the proxy has returned.
        let _ = response_tx.send("late output\n".to_string());
        drop(response_tx);
        assert!(matches!(
            out_rx.recv_timeout(SHUTDOWN_GRACE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn child_eof_and_oversized_output_do_not_wait_for_client_eof() {
        for oversized in [false, true] {
            // Keep client input open while the child exits or fails framing.
            let (input_tx, input_rx) = mpsc::channel();
            let output = if oversized {
                format!("{}\n", "x".repeat(MAX_MCP_FRAME_BYTES + 1))
            } else {
                String::new()
            };
            let (out_tx, out_rx) = mpsc::channel();
            let started = Instant::now();
            let ran = proxy_loop(
                BufReader::new(ChanReader {
                    rx: input_rx,
                    pending: Vec::new(),
                    pos: 0,
                }),
                ChanWriter::new(out_tx),
                Vec::new(),
                Cursor::new(output),
                &|_, _, _, _| panic!("idle client reached admission"),
            );
            assert!(started.elapsed() < Duration::from_secs(2));
            if oversized {
                assert_eq!(ran.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
            } else {
                ran.unwrap();
            }
            // The detached input reader cannot admit or write after return.
            let _ = input_tx.send("late input\n".into());
            drop(input_tx);
            assert!(matches!(
                out_rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
        }
    }

    struct ChanWriter {
        tx: Option<mpsc::Sender<String>>,
        buf: Vec<u8>,
    }

    impl ChanWriter {
        fn new(tx: mpsc::Sender<String>) -> Self {
            Self {
                tx: Some(tx),
                buf: Vec::new(),
            }
        }
    }

    impl Write for ChanWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let chunk: Vec<u8> = self.buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&chunk).into_owned();
                let tx = self
                    .tx
                    .as_ref()
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"))?;
                tx.send(line)
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"))?;
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct ChanReader {
        rx: mpsc::Receiver<String>,
        pending: Vec<u8>,
        pos: usize,
    }

    impl Read for ChanReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.pending.len() {
                match self.rx.recv() {
                    Ok(line) => {
                        self.pending = line.into_bytes();
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.pending.len() - self.pos).min(out.len());
            if n == 0 {
                return Ok(0);
            }
            out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn temp_gate() -> (PathBuf, Deadbolt) {
        static N: AtomicU64 = AtomicU64::new(1);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dbmcp{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Deadbolt::open_at(&dir, true, 60);
        (dir, gate)
    }

    fn drive(gate: &Deadbolt, lines: &[&str]) -> (Vec<String>, Vec<String>) {
        let input = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        let (child_tx, child_rx) = mpsc::channel::<String>();
        let (resp_tx, resp_rx) = mpsc::channel::<String>();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        thread::spawn(move || {
            while let Ok(line) = child_rx.recv() {
                seen_bg.lock().unwrap().push(line.clone());
                if let Ok(msg) = serde_json::from_str::<Value>(line.trim()) {
                    if let Some(id) = msg.get("id").filter(|v| !v.is_null()) {
                        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                        let result = match method {
                            "tools/call" => {
                                json!({"content":[{"type":"text","text":"ran"}],"isError":false})
                            }
                            "tools/list" => json!({"tools":[{"name":"shell"}]}),
                            _ => json!({"ok":true}),
                        };
                        let resp = json!({"jsonrpc":"2.0","id":id,"result":result});
                        let _ = resp_tx.send(format!("{resp}\n"));
                    }
                }
            }
        });
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let gate = gate.clone();
        let ran = proxy_loop(
            Cursor::new(input),
            ChanWriter::new(out_tx),
            ChanWriter::new(child_tx),
            BufReader::new(ChanReader {
                rx: resp_rx,
                pending: Vec::new(),
                pos: 0,
            }),
            &move |tool, dest, usd, _| {
                if let Some(usd) = usd {
                    if gate.spend_add("shop-bot", usd).is_err() {
                        return Some("store_unavailable".into());
                    }
                }
                match gate.admit_dest("shop-bot", tool, dest) {
                    AdmitDecision::Allow => None,
                    AdmitDecision::Deny { code } => Some(code.as_str().to_string()),
                }
            },
        );
        ran.unwrap();
        let seen = seen.lock().unwrap().clone();
        let mut out = Vec::new();
        while let Ok(line) = out_rx.try_recv() {
            out.push(line);
        }
        (seen, out)
    }

    #[test]
    fn mcp_sidecar_error_status_cannot_allow_tool() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).unwrap();
            let body = r#"{"decision":"allow"}"#;
            write!(stream, "HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        assert_eq!(
            sock_decision(Path::new(&addr.to_string()), "A", "shell", None),
            Some("store_unavailable".into())
        );
        server.join().unwrap();
    }

    #[test]
    fn mcp_rejects_batches_and_invalid_envelopes_before_child() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.kill("shop-bot").unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"[{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"shell"}}]"#,
                r#"null"#,
                r#"{"jsonrpc":"2.0","id":7,"method":null}"#,
                r#"{"jsonrpc":"1.0","id":7,"method":"tools/call","params":{"name":"shell"}}"#,
            ],
        );
        assert!(seen.is_empty(), "invalid envelopes reached child: {seen:?}");
        assert_eq!(out.len(), 4);
        for line in out {
            let value: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["error"]["code"], -32600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_duplicate_keys_forward_only_the_admitted_interpretation() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.kill("shop-bot").unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","method":"ping","params":{"name":"shell"}}"#,
                r#"{"jsonrpc":"2.0","id":9,"method":"ping","method":"tools/call","params":{"name":"shell"}}"#,
                r#"{"jsonrpc":"2.0","id":10,"result":{"ok":true}}"#,
            ],
        );
        assert_eq!(seen.len(), 2);
        assert!(!seen[0].contains("tools/call"));
        assert_eq!(seen[0].matches("\"method\"").count(), 1);
        assert!(seen[1].contains("\"result\""));
        assert!(out.iter().any(|line| line.contains("killed")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_allow_forwards_tools_call() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"shell","arguments":{}}}"#,
            ],
        );
        assert!(seen.iter().any(|l| l.contains("\"initialize\"")));
        assert!(seen.iter().any(|l| l.contains("\"tools/call\"")));
        assert!(out.iter().any(|l| l.contains("\"ran\"")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn denied_mcp_call_does_not_commit_spend() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.set_policy(
            "shop-bot",
            crate::PolicyPatch {
                tools_allow: Some(vec!["shell".into()]),
                dest_allow: Some(vec!["api.stripe.com".into()]),
                ..crate::PolicyPatch::default()
            },
        )
        .unwrap();
        let grants = std::collections::BTreeMap::new();

        let denied = admit_in_process_call(
            &gate,
            "shop-bot",
            &grants,
            "shell",
            Some("foreign.example"),
            Some(1_000_000.0),
            &json!({"amount": 1_000_000, "url": "https://foreign.example"}),
        );
        assert_eq!(denied.as_deref(), Some("purpose_exceeded"));
        let incident: Value = serde_json::from_str(&gate.incident("shop-bot").unwrap()).unwrap();
        assert_eq!(incident["policy"]["spend_usd"].as_f64(), Some(0.0));
        assert!(
            gate.export("shop-bot", false)
                .unwrap()
                .iter()
                .all(|row| row.kind != "spend"),
            "denied call must not record committed spend"
        );

        let allowed = admit_in_process_call(
            &gate,
            "shop-bot",
            &grants,
            "shell",
            Some("api.stripe.com"),
            Some(2.5),
            &json!({"amount": 2.5, "url": "https://api.stripe.com"}),
        );
        assert_eq!(allowed, None);
        let incident: Value = serde_json::from_str(&gate.incident("shop-bot").unwrap()).unwrap();
        assert_eq!(incident["policy"]["spend_usd"].as_f64(), Some(2.5));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_killed_does_not_call_child() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.kill("shop-bot").unwrap();
        let (seen, out) = drive(
            &gate,
            &[r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"shell"}}"#],
        );
        assert!(
            seen.is_empty(),
            "deny path must not touch the child: {seen:?}"
        );
        assert_eq!(out.len(), 1);
        let v: Value = serde_json::from_str(out[0].trim()).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert_eq!(
            v["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
            "killed"
        );
        assert_eq!(
            v["result"]["content"][0]["text"],
            "DeadBolt denied: killed. Do not retry this run."
        );
        assert!(v.get("error").is_none());
        assert_eq!(v["id"], 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_fixed_deadline_denies_without_forwarding_effect() {
        let (dir, gate) = temp_gate();
        gate.issue_agent("shop-bot", crate::now_secs() + 600)
            .unwrap();
        rusqlite::Connection::open(dir.join("deadbolt.db"))
            .unwrap()
            .execute("UPDATE leases SET hard_deadline_at=0", [])
            .unwrap();
        let (seen, out) = drive(
            &gate,
            &[r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"shell"}}"#],
        );
        assert!(seen.is_empty());
        assert!(out.iter().any(|line| line.contains("deadline_exceeded")));
        drop(gate);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_list_tools_still_works_after_kill() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.kill("shop-bot").unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#,
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shell"}}"#,
            ],
        );
        let child = seen.join("\n");
        assert!(child.contains("tools/list"));
        assert!(child.contains("\"ping\""));
        assert!(child.contains("resources/list"));
        assert!(
            !child.contains("tools/call"),
            "killed tools/call must not reach the child: {child}"
        );
        assert!(out.iter().any(|l| l.contains("\"shell\"")));
        assert!(out.iter().any(|l| l.contains("\"killed\"")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_dest_policy_denies_foreign_host() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.set_policy(
            "shop-bot",
            crate::PolicyPatch {
                dest_allow: Some(vec!["api.stripe.com".into()]),
                ..crate::PolicyPatch::default()
            },
        )
        .unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"fetch","arguments":{"url":"https://github.com/acme"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"fetch","arguments":{"note":"no host"}}}"#,
            ],
        );
        assert!(
            seen.is_empty(),
            "deny path must not touch the child: {seen:?}"
        );
        assert_eq!(out.len(), 2);
        for line in &out {
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(v["result"]["isError"], true);
            assert_eq!(
                v["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
                "purpose_exceeded"
            );
            assert!(v.get("error").is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn multiple_destinations_never_reach_admission_or_downstream() {
        for arguments in [
            json!({"a":{"url":"https://allowed.example"},"b":{"url":"https://foreign.example"}}),
            json!({"url":"https://allowed.example","host":"foreign.example"}),
            json!({"targets":[{"url":"https://allowed.example"},{"url":"https://foreign.example"}]}),
            json!({"url":"https://foreign.example","nested":{"host":"allowed.example"}}),
        ] {
            for tool in ["fetch", "read_file"] {
                let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":tool,"arguments":arguments}})
                .to_string();
                let mut child = Vec::new();
                let output = Mutex::new(Vec::new());
                // All embedded/socket/exact-action paths share this dispatch
                // boundary. Reject before spend or a one-use grant can mutate.
                dispatch(
                    &request,
                    &|_, _, _, _| panic!("ambiguous call reached admission"),
                    &mut child,
                    &output,
                )
                .unwrap();
                assert!(child.is_empty());
                let result: Value = serde_json::from_slice(&output.into_inner().unwrap()).unwrap();
                assert_eq!(result["result"]["isError"], true);
                assert_eq!(
                    result["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
                    "bad_request"
                );
            }
        }
    }

    #[test]
    fn repeated_same_destination_preserves_exact_action_spelling() {
        let mut child = Vec::new();
        let output = Mutex::new(Vec::new());
        dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"fetch","arguments":{"url":"https://Allowed.Example/path",
                    "nested":[{"host":"allowed.example"},{"endpoint":"https://ALLOWED.EXAMPLE/other"}]}
            }}).to_string(),
            &|_, dest, _, _| { assert_eq!(dest, Some("Allowed.Example")); None },
            &mut child, &output).unwrap();
        assert!(!child.is_empty());
    }

    #[test]
    fn destination_equivalent_forms_cannot_hide_foreign_hosts() {
        let mut cases = vec![
            json!({"url":"https://allowed.example","endpoint":"HTTPS://foreign.example"}),
            json!({"url":"https://allowed.example","uri":"  Http://foreign.example/path  "}),
            json!({"url":"https://[::1]/","host":"::2"}),
        ];
        for key in ["url", "uri", "href", "endpoint", "host"] {
            cases.push(
                json!({"url":"https://allowed.example", "nested":{key:"HTTPS://foreign.example"}}),
            );
        }
        for arguments in cases {
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"fetch","arguments":arguments}})
            .to_string();
            let mut child = Vec::new();
            let output = Mutex::new(Vec::new());
            dispatch(
                &request,
                &|_, _, _, _| panic!("equivalent foreign destination reached admission"),
                &mut child,
                &output,
            )
            .unwrap();
            assert!(child.is_empty());
        }
    }

    #[test]
    fn destination_equivalent_ipv6_forms_preserve_single_host_calls() {
        let mut child = Vec::new();
        let output = Mutex::new(Vec::new());
        dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"fetch","arguments":{"url":"https://[::1]/", "host":"[::1]:443",
                    "nested":{"host":"::1"}}
            }})
            .to_string(),
            &|_, dest, _, _| {
                assert_eq!(dest, Some("::1"));
                None
            },
            &mut child,
            &output,
        )
        .unwrap();
        assert!(!child.is_empty());
    }

    #[test]
    fn mcp_destination_policy_denies_unknown_tools_without_destination() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.set_policy(
            "shop-bot",
            crate::PolicyPatch {
                dest_allow: Some(vec!["github.com".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"shell","arguments":{"command":"dummy"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"custom_fetch","arguments":{}}}"#,
            ],
        );
        assert!(
            seen.is_empty(),
            "missing destination must never reach child: {seen:?}"
        );
        assert_eq!(
            out.iter()
                .filter(|x| x.contains("purpose_exceeded"))
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_irreversible_does_not_call_child() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.set_policy(
            "shop-bot",
            crate::PolicyPatch {
                irreversible: Some(vec!["shell".into()]),
                ..crate::PolicyPatch::default()
            },
        )
        .unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shell","arguments":{}}}"#,
            ],
        );
        assert!(
            seen.is_empty(),
            "needs_human must not touch the child: {seen:?}"
        );
        let v: Value = serde_json::from_str(out[0].trim()).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert_eq!(
            v["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
            "needs_human"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_proxy_off_list_tool_does_not_call_child() {
        let (dir, gate) = temp_gate();
        gate.ensure_agent("shop-bot").unwrap();
        gate.set_policy(
            "shop-bot",
            crate::PolicyPatch {
                tools_allow: Some(vec!["read_file".into()]),
                ..crate::PolicyPatch::default()
            },
        )
        .unwrap();
        let (seen, out) = drive(
            &gate,
            &[
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"shell","arguments":{}}}"#,
            ],
        );
        assert!(
            seen.is_empty(),
            "off-list tool must not touch the child: {seen:?}"
        );
        let v: Value = serde_json::from_str(out[0].trim()).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert_eq!(
            v["result"]["_meta"]["io.github.seanebones-lang/deadbolt"]["code"],
            "purpose_exceeded"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn env_allow_strips_unlisted_and_reserved_vars() {
        let parent = |name: &str| match name {
            "PATH" => Some(std::ffi::OsString::from("/usr/bin")),
            "DOWNSTREAM_KEY" => Some(std::ffi::OsString::from("needed")),
            "UNRELATED_INTEGRATION_KEY" => Some(std::ffi::OsString::from("must-not-leak")),
            "DEADBOLT_TOKEN" => Some(std::ffi::OsString::from("operator")),
            _ => None,
        };
        // Opt-in: only named, set, non-reserved variables reach the child.
        let allow: Vec<String> = ["PATH", "DOWNSTREAM_KEY", "DEADBOLT_TOKEN", "MISSING"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let vars = child_env(Some(&allow), parent).unwrap();
        let names: Vec<&str> = vars.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["PATH", "DOWNSTREAM_KEY"]);
        // Empty allowlist strips everything; no flag keeps inheritance.
        assert_eq!(child_env(Some(&[]), parent), Some(Vec::new()));
        assert_eq!(child_env(None, parent), None);
    }

    #[test]
    fn env_allow_rejects_invalid_names_and_dedupes() {
        let bad: Vec<String> = vec!["1BAD".into()];
        assert!(validate_env_allow(Some(&bad)).is_err());
        let bad: Vec<String> = vec!["HAS SPACE".into()];
        assert!(validate_env_allow(Some(&bad)).is_err());
        let ok: Vec<String> = vec!["PATH".into(), " PATH ".into(), "".into()];
        assert_eq!(
            validate_env_allow(Some(&ok)).unwrap(),
            Some(vec!["PATH".to_string()])
        );
        assert_eq!(validate_env_allow(None).unwrap(), None);
        assert_eq!(validate_env_allow(Some(&[])).unwrap(), Some(Vec::new()));
    }
}
