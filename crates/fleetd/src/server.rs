//! A tiny HTTP-over-UDS server (PLAN §5). Reads are answered here, on the connection's own
//! thread: from the poll's snapshot, the ledger opened read-only, and the server's own forge and
//! tracker adapters, so a read never waits on the scheduler's loop. So is a write that touches
//! only the forge or the tracker. A ledger write relays to the single-writer scheduler over a
//! channel, as a `Command`, with any forge poll it's checked against done here first.
//!
//! HTTP is the *language* (GET /context → JSON); a Unix-domain socket *file* is the
//! *door* (no TCP port; auth = filesystem permissions; SSH-forwardable later). It
//! doesn't justify an async runtime — a `UnixListener` + a thread per connection is
//! plenty.

use crate::scheduler::{Command, ControlTarget, Pulse, STALLED};
use crate::Snapshot;
use anyhow::Result;
use domain::ports::{Ledger, Forge, SessionRepo, ShipRepo, TicketRepo, Tracker};
use domain::{CogState, ConvoyKey, CrewKind, Order, Ruler, TicketKey};
use ledger::SqliteLedger;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::Sender;

/// The deployment facts fixed at startup, answered without touching the writer: the project
/// checkout (`GET /project`), each cog kind's launch env (`GET /settings-env?kind=`), and the
/// defaults a dispatch that omits them inherits.
pub struct Deployment {
    /// The resolved `[project] path`.
    pub project: String,
    /// origin's default branch (`origin/main`), read from the project checkout at boot.
    pub default_branch: String,
    /// The forge can stack MRs (`Forge::stacks`). Without it a dispatch must fork the default branch.
    pub stacks: bool,
    /// Each cog kind's provider env prefix (`Config::provider_env`), by kind: what fleetd launches it with.
    pub provider_env: std::collections::BTreeMap<String, String>,
    pub ci_retries: u32,
}

/// What the server reads with, off the loop: the ledger's path (each read opens it read-only, which
/// WAL lets run beside the writer) and its own forge and tracker adapters.
pub struct Reader {
    pub ledger: String,
    pub forge: Box<dyn Forge + Send + Sync>,
    pub tracker: Box<dyn Tracker + Send + Sync>,
}

impl Reader {
    fn ledger(&self) -> Result<SqliteLedger> {
        SqliteLedger::open_readonly(&self.ledger)
    }
}

/// Refuse to start when another fleetd already answers on `path` — one writer per ledger. A socket
/// file nobody answers is a crash's leftover, which `serve` clears.
pub fn refuse_if_running(path: &str) -> Result<()> {
    anyhow::ensure!(UnixStream::connect(path).is_err(), "fleetd is already running on {path}");
    Ok(())
}

/// Bind the socket (clearing any stale file) and serve forever. `cmds` is the write
/// channel to the scheduler; each connection gets its own clone.
pub fn serve(path: &str, snapshot: Snapshot, cmds: Sender<Command>, deployment: Deployment, reader: Reader, pulse: Pulse) -> Result<()> {
    let (deployment, reader) = (std::sync::Arc::new(deployment), std::sync::Arc::new(reader));
    let _ = std::fs::remove_file(path); // a leftover socket from a crash would block bind
    let listener = UnixListener::bind(path)?;
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                let snapshot = snapshot.clone();
                let cmds = cmds.clone();
                let (deployment, reader) = (deployment.clone(), reader.clone());
                let pulse = pulse.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle(&mut s, &snapshot, &cmds, &deployment, &reader, &pulse) {
                        tracing::warn!("connection error: {e}");
                    }
                });
            }
            Err(e) => tracing::warn!("accept error: {e}"),
        }
    }
    Ok(())
}

fn handle(
    stream: &mut UnixStream,
    snapshot: &Snapshot,
    cmds: &Sender<Command>,
    deployment: &Deployment,
    reader: &Reader,
    pulse: &Pulse,
) -> std::io::Result<()> {
    let request = read_request(stream)?;
    let (method, path) = parse_request_line(&request);
    let (method, path) = (method.as_deref(), path.as_deref());
    let response = match off_loop_route(method, path, &request, snapshot, deployment, reader, cmds) {
        Some(answer) => answer,
        None => busy(pulse, STALLED).unwrap_or_else(|| loop_route(method, path, &request, cmds, deployment, reader)),
    };
    stream.write_all(response.as_bytes())
}

/// What's answered on this thread, never queued on the loop (so never refused as busy): the reads,
/// and the writes that touch only the forge or the tracker (the single-writer rule binds the
/// ledger). `None`: a route for the loop.
fn off_loop_route(
    method: Option<&str>,
    path: Option<&str>,
    request: &str,
    snapshot: &Snapshot,
    deployment: &Deployment,
    reader: &Reader,
    cmds: &Sender<Command>,
) -> Option<String> {
    Some(match (method, path) {
        (Some("GET"), Some(p)) if p.starts_with("/context?convoy=") => handle_convoy_view(reader, p),
        (Some("GET"), Some("/context")) => {
            let body = serde_json::to_string(&*snapshot.lock().unwrap())
                .unwrap_or_else(|_| "[]".into());
            http_response("200 OK", "application/json", &body)
        }
        (Some("GET"), Some("/health")) => http_response("200 OK", "text/plain", "ok"),
        (Some("GET"), Some("/project")) => http_response("200 OK", "text/plain", &deployment.project),
        (Some("GET"), Some(p)) if p.starts_with("/settings-env?kind=") => match deployment.provider_env.get(&p["/settings-env?kind=".len()..]) {
            Some(env) => http_response("200 OK", "text/plain", env),
            None => http_response("400 Bad Request", "text/plain", "unknown cog kind"),
        },
        (Some("GET"), Some(p)) if p.starts_with("/packet") => handle_packet(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/review") => handle_review(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/ci?") => handle_ci(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/ci-job?") => handle_ci_job(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/ship?") => handle_ship(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/crossings?") => handle_crossings(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/diff?") => handle_diff(reader, p),
        (Some("GET"), Some(p)) if p.starts_with("/ticket?") => handle_ticket_view(reader, p),
        (Some("POST"), Some("/ticket-search")) => handle_ticket_search(request, reader),
        (Some("POST"), Some("/review-post")) => handle_review_post(request, reader, cmds),
        (Some("POST"), Some("/reply")) => handle_reply(request, reader, cmds),
        (Some("POST"), Some("/rereview")) => handle_rereview(request, reader),
        (Some("POST"), Some(p)) if p.starts_with("/rebase") => handle_rebase(reader, p),
        (Some("POST"), Some(p)) if p.starts_with("/retry-ci?") => handle_retry_ci(reader, deployment.ci_retries, p),
        (Some("POST"), Some("/ticket-new")) => handle_ticket_new(request, reader),
        (Some("POST"), Some("/ticket-fields")) => handle_ticket_fields(request, reader),
        (Some("POST"), Some("/ticket-sprint")) => handle_ticket_sprint(request, reader),
        (Some("POST"), Some("/ticket-comment")) => handle_ticket_comment(request, reader),
        _ => return None,
    })
}

/// The writes that touch the ledger (and the reads that need the scheduler's config): each relayed
/// to the loop.
fn loop_route(method: Option<&str>, path: Option<&str>, request: &str, cmds: &Sender<Command>, deployment: &Deployment, reader: &Reader) -> String {
    match (method, path) {
        (Some("POST"), Some("/status")) => handle_status(request, cmds, reader),
        (Some("POST"), Some("/dispatch")) => handle_dispatch(request, cmds, deployment),
        (Some("POST"), Some("/hand")) => handle_hand(request, cmds),
        (Some("POST"), Some("/convoy-open")) => handle_convoy(request, cmds, true),
        (Some("POST"), Some("/convoy-close")) => handle_convoy(request, cmds, false),
        (Some("POST"), Some("/convoy-add")) => handle_convoy_member(request, cmds, true),
        (Some("POST"), Some("/convoy-remove")) => handle_convoy_member(request, cmds, false),
        (Some("POST"), Some("/anchor")) => handle_hold(request, cmds, Hold::Anchor),
        (Some("POST"), Some("/weigh")) => handle_hold(request, cmds, Hold::Weigh),
        (Some("POST"), Some("/sink")) => handle_hold(request, cmds, Hold::Sink),
        (Some("POST"), Some("/send")) => handle_send(request, cmds),
        (Some("POST"), Some("/anchor-ticket")) => handle_anchor_ticket(request, cmds, true),
        (Some("POST"), Some("/weigh-ticket")) => handle_anchor_ticket(request, cmds, false),
        (Some("POST"), Some("/rework")) => handle_rework(request, cmds),
        (Some("POST"), Some("/inspection")) => handle_inspection(request, cmds),
        (Some("POST"), Some("/ruling")) => handle_ruling(request, cmds),
        (Some("POST"), Some("/recommend")) => handle_recommend(request, cmds),
        (Some("POST"), Some("/memory")) => handle_memory(request, cmds),
        (Some("POST"), Some("/launch")) => handle_launch(request, cmds, deployment),
        (Some("POST"), Some("/arm")) => handle_arm(request, cmds),
        (Some("POST"), Some("/moor")) => handle_moor(request, cmds),
        (Some("POST"), Some("/ticket-link")) => handle_ticket_link(request, cmds),
        (Some("POST"), Some("/ticket-epic")) => handle_ticket_epic(request, cmds),
        (Some("POST"), Some("/ticket-edit")) => handle_ticket_edit(request, cmds),
        (Some("POST"), Some("/propose")) => handle_propose(request, cmds),
        (Some("POST"), Some("/amend")) => handle_amend(request, cmds),
        (Some("POST"), Some("/amendment")) => handle_amendment(request, cmds),
        (Some("POST"), Some("/decommission")) => handle_decommission(request, cmds, false),
        (Some("POST"), Some("/recall")) => handle_decommission(request, cmds, true),
        (Some("POST"), Some("/proposal-accept")) => handle_proposal(request, cmds, true),
        (Some("POST"), Some("/proposal-drop")) => handle_proposal(request, cmds, false),
        (Some("GET"), Some("/settings")) => handle_settings_list(cmds),
        (Some("POST"), Some("/settings")) => handle_setting(request, cmds),
        _ => http_response("404 Not Found", "text/plain", "not found"),
    }
}

/// The `503` for a write while one step has held the loop `after` or more (`STALLED`): refused,
/// never queued, so it can't run late behind the stall (or twice, on a retry). Reads never ask.
fn busy(pulse: &Pulse, after: std::time::Duration) -> Option<String> {
    let (step, held) = pulse.stalled(after)?;
    let why = format!("fleetd busy: its {step} has held the loop for {}; nothing was queued, try again later", span(held));
    tracing::warn!("{why}");
    Some(http_response("503 Service Unavailable", "text/plain", &why))
}

/// A duration as an operator reads it: `38h 2m`, `3m 10s`, `45s`.
fn span(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        3600.. => format!("{}h {}m", s / 3600, s % 3600 / 60),
        60.. => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{s}s"),
    }
}

/// `POST /status` — parse the wire DTO, validate it authoritatively (the cog + state
/// must parse into `domain` types), relay to the writer, and await its outcome.
fn handle_status(request: &str, cmds: &Sender<Command>, reader: &Reader) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::StatusReport = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let cog = dto.target.cog.clone();
    let target = match ControlTarget::from_wire(dto.target) {
        Ok(t) => t,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e),
    };
    let state = match CogState::parse(target.kind(), &dto.state) {
        Some(s) => s,
        None => {
            let msg = format!("invalid state '{}' for cog '{cog}': one of {}", dto.state, CogState::names(target.kind()).join(", "));
            return http_response("400 Bad Request", "text/plain", &msg);
        }
    };
    // The forge poll a report needs runs here, so the loop only records it.
    let polled = reader.ledger().ok().and_then(|l| crate::scheduler::status_poll(&l, &*reader.forge, &target, state));
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let cmd = Command::RecordStatus {
        target,
        state,
        last_action: dto.last_action,
        polled,
        reply: reply_tx,
    };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(note)) => http_response("200 OK", "text/plain", &note),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// Parse a client-sent ticket key — or the `400` response to return. Keys are validated at
/// the edge (`<PREFIX>-<n>`), never passed through raw.
/// Largest request accepted — far above any real packet (an MR description is a few KB).
const MAX_REQUEST: usize = 1 << 20;

/// Read one request: the head, then its `Content-Length` body. A single `read` would cut a body
/// that spans buffers (an MR description); the client keeps its end open, so EOF can't delimit it.
fn read_request(stream: &mut impl Read) -> std::io::Result<String> {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
    loop {
        let n = stream.read(&mut chunk)?;
        buf.extend_from_slice(&chunk[..n]);
        let done = buf.windows(4).position(|w| w == b"\r\n\r\n").is_some_and(|end| {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            buf.len() >= end + 4 + len
        });
        if n == 0 || done || buf.len() > MAX_REQUEST {
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
    }
}

fn parse_ticket(s: &str) -> Result<TicketKey, String> {
    TicketKey::parse(s).map_err(|e| http_response("400 Bad Request", "text/plain", &e.to_string()))
}

/// `POST /dispatch` — parse the order packet, stamp `created_at`, relay to the writer.
/// The ledger's FK (ticket must exist on the board) is the authoritative check.
fn handle_dispatch(request: &str, cmds: &Sender<Command>, deployment: &Deployment) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::DispatchOrder = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let fork_from = dto.fork_from.unwrap_or_else(|| deployment.default_branch.clone());
    let branch = |r: &str| r.strip_prefix("origin/").unwrap_or(r).to_string();
    if !deployment.stacks && branch(&fork_from) != branch(&deployment.default_branch) {
        let why = format!(
            "this forge can't stack MRs: fork {} instead of {fork_from} (or wait for the parent to merge)",
            deployment.default_branch
        );
        return http_response("400 Bad Request", "text/plain", &why);
    }
    let order = Order {
        ticket,
        auto_impl: dto.auto_impl,
        fork_from,
        ac_summary: dto.ac_summary,
        park_at: dto.park_at,
        worktree_path: dto.worktree_path,
        created_at: crate::now_rfc3339(),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Dispatch { order, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /hand` — launch a ticketless operator-driven hand in a worktree (no order, no ticket).
fn handle_hand(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::HandLaunch = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::LaunchHand { worktree_path: dto.worktree_path, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /convoy-open` | `/convoy-close` — parse the convoy command and relay to the writer.
/// `open=true` opens (idempotent create, optional title); `open=false` closes (the captain's
/// "all delivered" sign-off → reconcile reaps the captain next tick).
fn handle_convoy(request: &str, cmds: &Sender<Command>, open: bool) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::ConvoyCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let key = match ConvoyKey::parse(&dto.key) {
        Ok(k) => k,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e.to_string()),
    };
    let goal = match dto.goal.as_deref().map(TicketKey::parse).transpose() {
        Ok(g) => g,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e.to_string()),
    };
    if open {
        return relay(cmds, |reply| Command::OpenConvoy { key, title: dto.title, plan: dto.plan, goal, standing: dto.standing, delegation: dto.delegation, reply });
    }
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::CloseConvoy { key, captain: dto.captain, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /convoy-add` (`add`; reply says what it left) or `/convoy-remove` — a convoy's membership.
fn handle_convoy_member(request: &str, cmds: &Sender<Command>, add: bool) -> String {
    let parsed = parse_body::<wire::ConvoyMemberCmd>(request).and_then(|dto| {
        let convoy = ConvoyKey::parse(&dto.convoy).map_err(|e| http_response("400 Bad Request", "text/plain", &e.to_string()))?;
        Ok((convoy, parse_ticket(&dto.ticket)?, dto.hand))
    });
    match parsed {
        Ok((convoy, ticket, hand)) if add => relay(cmds, |reply| Command::AddToConvoy { convoy, ticket, hand, reply }),
        Ok((convoy, ticket, _)) => relay(cmds, |reply| Command::RemoveFromConvoy { convoy, ticket, reply }),
        Err(r) => r,
    }
}

/// `GET /context?convoy=PROJ-N` — the convoy's ticket slice (each with `ready`/`dispatched`) as
/// JSON. The captain's boot read.
fn handle_convoy_view(reader: &Reader, path: &str) -> String {
    let convoy = path
        .split_once("?convoy=")
        .map(|(_, rest)| rest.split('&').next().unwrap_or("").trim())
        .unwrap_or("");
    if convoy.is_empty() {
        return http_response("400 Bad Request", "text/plain", "missing ?convoy=");
    }
    let convoy = match ConvoyKey::parse(convoy) {
        Ok(k) => k,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e.to_string()),
    };
    answer(reader.ledger().and_then(|l| crate::scheduler::build_convoy_view(&l, &convoy, reader.forge.stacks())))
}

/// `GET /packet?ticket=PROJ-N` — the composed `{order, ship, snapshot, ticket}` as JSON. The
/// sailor's boot read.
fn handle_packet(reader: &Reader, path: &str) -> String {
    let ticket = path
        .split_once("?ticket=")
        .map(|(_, rest)| rest.split('&').next().unwrap_or("").trim())
        .unwrap_or("");
    if ticket.is_empty() {
        return http_response("400 Bad Request", "text/plain", "missing ?ticket=");
    }
    let ticket = match parse_ticket(ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    answer(reader.ledger().and_then(|l| crate::scheduler::build_packet(&l, &ticket)))
}

/// `GET /review?iid=N` — the MR's fresh `{open_threads, floating_notes}` as JSON.
fn handle_review(reader: &Reader, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    let ledger = reader.ledger().ok();
    let ship = ledger.as_ref().and_then(|l| l.get_by_iid(iid).ok().flatten());
    let since = ledger.as_ref().zip(ship.as_ref().and_then(|s| s.ticket.as_ref())).and_then(|(l, t)| last_sweep_began(l, t));
    let pilot = ship.map(|s| s.pilot).unwrap_or_default();
    answer(reader.forge.review_state(iid, &pilot).map(|r| r.replied_since(since.as_deref())))
}

fn last_sweep_began(ledger: &impl Ledger, ticket: &TicketKey) -> Option<String> {
    SessionRepo::for_ticket(ledger, ticket)
        .ok()?
        .into_iter()
        .filter(|s| matches!(s.kind, CrewKind::Worker | CrewKind::Sailor | CrewKind::Hand) && s.ended_at.is_some())
        .map(|s| s.created_at)
        .max()
}

/// `GET /ship?iid=N` — one ship (ours or an ally's) with its snapshot and fetch ref.
fn handle_ship(reader: &Reader, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    answer(reader.ledger().and_then(|l| crate::scheduler::ship_view(&l, &*reader.forge, iid)))
}

/// `GET /crossings?iid=N[&brief=1]` — the MR beside our open tickets: what their MRs share with it,
/// and (unless brief) each ticket's text.
fn handle_crossings(reader: &Reader, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    let brief = query(path, "brief").is_some_and(|b| b == "1");
    answer(reader.ledger().and_then(|l| crate::crossings::crossings(&l, &*reader.tracker, &*reader.forge, iid, brief)))
}

/// `GET /diff?iid=N&path=<percent-encoded>` — the MR's diff of one file.
fn handle_diff(reader: &Reader, path: &str) -> String {
    let (Some(iid), Some(file)) = (parse_iid(path), query(path, "path").and_then(wire::pct_decode)) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid= or &path=");
    };
    match reader.forge.file_diff(iid, &file) {
        Ok(diff) => http_response("200 OK", "text/plain", &diff),
        Err(e) => http_response("409 Conflict", "text/plain", &format!("{e:#}")),
    }
}

/// One query parameter's raw (still encoded) value.
fn query<'a>(path: &'a str, key: &str) -> Option<&'a str> {
    path.split_once('?')?.1.split('&').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// `POST /review-post` — post one review comment on an MR, approving it when asked.
fn handle_review_post(request: &str, reader: &Reader, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let cmd: wire::ReviewPostCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    if cmd.body.trim().is_empty() {
        return http_response("400 Bad Request", "text/plain", "a review needs a body");
    }
    said(reader.ledger().and_then(|l| crate::scheduler::post_review(&l, &*reader.forge, &cmd)).map(|outcomes| {
        if let Some(cog) = cmd.cog.clone().filter(|_| !outcomes.is_empty()) {
            let outcomes = outcomes.into_iter().map(|o| (o, None)).collect();
            let _ = cmds.send(Command::RecordOutcomes { cog, iid: cmd.iid, outcomes });
        }
        "posted".into()
    }))
}

/// `POST /rereview` — re-request a review from a reviewer holding a change request.
fn handle_rereview(request: &str, reader: &Reader) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let cmd: wire::RereviewCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    if cmd.user.trim().is_empty() {
        return http_response("400 Bad Request", "text/plain", "a re-request needs a user");
    }
    said(reader.forge.rereview(cmd.iid, &cmd.user).map(|asked| match asked {
        true => format!("re-requested {}'s review", cmd.user),
        false => format!("{} holds no change request", cmd.user),
    }))
}

/// `POST /reply` — answer one review thread, resolving it when asked.
fn handle_reply(request: &str, reader: &Reader, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let cmd: wire::ReplyCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    if cmd.thread.trim().is_empty() || cmd.body.trim().is_empty() {
        return http_response("400 Bad Request", "text/plain", "a reply needs a thread and a body");
    }
    let pilot = reader.ledger().ok().and_then(|l| l.get_by_iid(cmd.iid).ok().flatten()).map(|s| s.pilot).unwrap_or_default();
    said(crate::scheduler::reply_review(&*reader.forge, &cmd, &pilot).map(|outcomes| {
        if let Some(cog) = cmd.cog.clone().filter(|_| !outcomes.is_empty()) {
            let _ = cmds.send(Command::RecordOutcomes { cog, iid: cmd.iid, outcomes });
        }
        "replied".into()
    }))
}

/// `GET /ci?iid=N` — the MR's CI: status + every failed job with its log tail.
fn handle_ci(reader: &Reader, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    answer(reader.forge.ci(iid))
}

/// The open MRs `/ci-job` checks at most, and the failures of the job that make it fleet-wide.
const CI_JOB_CHECKS: usize = 15;
const CI_JOB_MATCHES: usize = 2;

/// `GET /ci-job?iid=N&job=<percent-encoded>` — is the job's failure on `iid` fleet-wide? The same job
/// on other open MRs, ours and allies', newest first: those whose pipeline the ledger has failed,
/// none of `iid`'s own stack (its ticket, what it waits on, what waits on it). At most
/// `CI_JOB_CHECKS` checked, stopping at `CI_JOB_MATCHES` that fail it too; each with the job's first
/// failure line, to compare with `iid`'s.
fn handle_ci_job(reader: &Reader, path: &str) -> String {
    let (Some(iid), Some(job)) = (parse_iid(path), query(path, "job").and_then(wire::pct_decode)) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid= or &job=");
    };
    let checked = reader.ledger().and_then(|l| ci_job_candidates(&l, iid)).and_then(|ships| {
        let (mut mrs, mut matches) = (Vec::new(), 0);
        for ship in ships.into_iter().take(CI_JOB_CHECKS) {
            let failed = reader.forge.ci(ship.iid)?.failed.into_iter().find(|j| j.name == job);
            let error = failed.as_ref().and_then(|j| j.log_excerpt.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string));
            matches += usize::from(failed.is_some());
            mrs.push(serde_json::json!({ "iid": ship.iid, "ticket": ship.ticket.map(|t| t.0), "failed": failed.is_some(), "error": error }));
            if matches == CI_JOB_MATCHES {
                break;
            }
        }
        Ok(serde_json::json!({ "job": job, "fleet_wide": matches == CI_JOB_MATCHES, "mrs": mrs }))
    });
    answer(checked)
}

/// The MRs `/ci-job` may check for `iid`: open, a failed pipeline in the ledger, outside `iid`'s own
/// stack, newest first.
fn ci_job_candidates(ledger: &impl Ledger, iid: i64) -> Result<Vec<domain::Ship>> {
    let armada = ShipRepo::armada(ledger)?;
    let own = armada.iter().find(|s| s.iid == iid).and_then(|s| s.ticket.clone());
    let mut stack: Vec<TicketKey> = own.iter().cloned().collect();
    if let Some(own) = &own {
        let board = TicketRepo::board(ledger)?;
        stack.extend(board.iter().filter(|t| &t.key == own).flat_map(|t| t.blocked_by.clone()));
        stack.extend(board.iter().filter(|t| t.blocked_by.contains(own)).map(|t| t.key.clone()));
    }
    let mut out = Vec::new();
    for ship in armada {
        let outside = ship.iid != iid && ship.ticket.as_ref().is_none_or(|t| !stack.contains(t));
        let red = ShipRepo::snapshot(ledger, &ship.id)?.is_some_and(|s| {
            matches!(s.state, domain::ShipState::Open | domain::ShipState::Draft) && s.pipeline == Some(domain::PipelineStatus::Failed)
        });
        if ship.ended_at.is_none() && outside && red {
            out.push(ship);
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.iid));
    Ok(out)
}

/// `POST /retry-ci?iid=N` — re-run the MR's failed CI jobs.
fn handle_retry_ci(reader: &Reader, ci_retries: u32, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    match reader.forge.failed_runs(iid).map(|runs| spent(&runs, ci_retries)) {
        Ok(Some(why)) => http_response("409 Conflict", "text/plain", &why),
        Ok(None) => said(reader.forge.retry_ci(iid).map(|()| "retried".into())),
        Err(e) => said(Err(e)),
    }
}

fn spent(runs: &std::collections::BTreeMap<String, u32>, ci_retries: u32) -> Option<String> {
    let (job, n) = runs.iter().find(|(_, n)| **n > ci_retries)?;
    Some(format!("{job} failed {n} times on this head, past ci_retries = {ci_retries}: not retried"))
}

/// `POST /rebase?iid=N` — a server-side rebase on the forge, and its outcome.
fn handle_rebase(reader: &Reader, path: &str) -> String {
    let Some(iid) = parse_iid(path) else {
        return http_response("400 Bad Request", "text/plain", "missing/invalid ?iid=");
    };
    said(reader.forge.rebase(iid).map(|()| "rebased".into()))
}

/// `POST /arm` — arm a ticket's open MR; 409 with the reason when it's held or blocked.
fn handle_arm(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::ArmCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Arm { ticket, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "armed"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /moor` — moor a ticket's MR (kept sailing, never armed) or cast it off.
fn handle_moor(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::MoorCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Moor { ticket, moored: dto.moored, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", if dto.moored { "moored" } else { "cast off" }),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `GET /ticket?ticket=<KEY>` — a ticket's full text, read through the tracker.
fn handle_ticket_view(reader: &Reader, path: &str) -> String {
    let key = path.split_once("?ticket=").map(|(_, rest)| rest.split('&').next().unwrap_or("").trim()).unwrap_or("");
    let ticket = match parse_ticket(key) {
        Ok(t) => t,
        Err(r) => return r,
    };
    answer(reader.ledger().and_then(|l| crate::scheduler::read_ticket(&l, &*reader.tracker, &ticket)))
}

/// `POST /ticket-new` — create a ticket; reply with its key.
fn handle_ticket_new(request: &str, reader: &Reader) -> String {
    let parsed = parse_body::<wire::TicketNewCmd>(request).and_then(|dto| Ok((parse_captain(dto.captain.clone())?, parse_draft(dto)?)));
    let (captain, mut draft) = match parsed {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Some(c) = captain {
        if let Err(e) = reader.ledger().and_then(|l| crate::scheduler::delegated(&l, &c)) {
            return http_response("409 Conflict", "text/plain", &format!("{e:#}"));
        }
        if draft.convoy.as_ref().is_some_and(|d| d != &c) {
            return http_response("409 Conflict", "text/plain", &format!("a captain files only into its own convoy {}", c.0));
        }
        draft.convoy = Some(c);
    }
    said(reader.tracker.create(&draft).map(|k| k.0))
}

/// `POST /propose` — hold a cog's proposal for the operator; reply with its id.
fn handle_propose(request: &str, cmds: &Sender<Command>) -> String {
    let parsed = parse_body::<wire::ProposeCmd>(request).and_then(|dto| {
        let from = dto.from_ticket.as_deref().map(parse_ticket).transpose()?;
        let proposed = match dto.proposed {
            wire::ProposedCmd::New(draft) => domain::Proposed::New(parse_draft(draft)?),
            wire::ProposedCmd::Existing { ticket, why, convoy } if !why.trim().is_empty() => {
                let convoy = convoy.as_deref().map(ConvoyKey::parse).transpose();
                let convoy = convoy.map_err(|e| http_response("400 Bad Request", "text/plain", &e.to_string()))?;
                domain::Proposed::Existing { ticket: parse_ticket(&ticket)?, why, convoy }
            }
            wire::ProposedCmd::Existing { .. } => {
                return Err(http_response("400 Bad Request", "text/plain", "an existing ticket needs a why"))
            }
        };
        Ok((from, proposed))
    });
    match parsed {
        Ok((from, proposed)) => relay(cmds, |reply| Command::Propose { from, proposed, reply }),
        Err(r) => r,
    }
}

fn handle_amend(request: &str, cmds: &Sender<Command>) -> String {
    let parsed = parse_body::<wire::AmendCmd>(request).and_then(|dto| {
        if dto.edit.trim().is_empty() {
            return Err(http_response("400 Bad Request", "text/plain", "an amendment carries the exact edit"));
        }
        Ok((parse_ticket(&dto.from_ticket)?, parse_ticket(&dto.ticket)?, dto.edit, dto.threads))
    });
    match parsed {
        Ok((from, ticket, edit, threads)) => relay(cmds, |reply| Command::FileAmendment { from, ticket, edit, threads, reply }),
        Err(r) => r,
    }
}

fn handle_amendment(request: &str, cmds: &Sender<Command>) -> String {
    let parsed = parse_body::<wire::AmendmentCmd>(request).and_then(|dto| Ok((parse_captain(dto.captain.clone())?, dto)));
    match parsed {
        Ok((captain, dto)) => relay(cmds, |reply| Command::SettleAmendment { id: domain::AmendmentId(dto.id), refer: dto.refer, applied: dto.applied, why: dto.why, captain, reply }),
        Err(r) => r,
    }
}

/// `POST /decommission` — withdraw a ticket from the fleet for good — or `POST /recall` (`recall`):
/// back to the backlog, its work forgotten. Reply with what was done.
fn handle_decommission(request: &str, cmds: &Sender<Command>, recall: bool) -> String {
    let parsed = parse_body::<wire::DecommissionCmd>(request).and_then(|dto| {
        if dto.reason.trim().is_empty() {
            let verb = if recall { "recall" } else { "decommission" };
            return Err(http_response("400 Bad Request", "text/plain", &format!("a {verb} needs a reason")));
        }
        if dto.weigh && !recall {
            return Err(http_response("400 Bad Request", "text/plain", "a decommission cancels the ticket: only a recall weighs it"));
        }
        Ok((parse_ticket(&dto.ticket)?, dto.reason, dto.weigh))
    });
    match parsed {
        Ok((ticket, reason, weigh)) if recall => relay(cmds, |reply| Command::Recall { ticket, reason, weigh, reply }),
        Ok((ticket, reason, _)) => relay(cmds, |reply| Command::Decommission { ticket, reason, reply }),
        Err(r) => r,
    }
}

/// `POST /proposal-accept` (`accept`: reply with the ticket it became or was) or `/proposal-drop`.
fn handle_proposal(request: &str, cmds: &Sender<Command>, accept: bool) -> String {
    let dto: wire::ProposalCmd = match parse_body(request) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let id = domain::ProposalId(dto.id);
    let lane = match parse_captain(dto.captain) {
        Ok(Some(convoy)) => match dto.why.filter(|w| !w.trim().is_empty()) {
            Some(why) => Some(crate::scheduler::Lane { convoy, why }),
            None => Some(crate::scheduler::Lane { convoy, why: String::new() }),
        },
        Ok(None) => None,
        Err(r) => return r,
    };
    if !accept {
        return relay(cmds, |reply| Command::DropProposal { id, lane, reply });
    }
    match dto.convoy.as_deref().map(ConvoyKey::parse).transpose() {
        Ok(convoy) => relay(cmds, |reply| Command::AcceptProposal { id, convoy, lane, reply }),
        Err(e) => http_response("400 Bad Request", "text/plain", &e.to_string()),
    }
}

fn handle_recommend(request: &str, cmds: &Sender<Command>) -> String {
    let parsed = parse_body::<wire::RecommendCmd>(request).and_then(|dto| {
        if dto.body.trim().is_empty() {
            return Err(http_response("400 Bad Request", "text/plain", "a recommendation says what to do"));
        }
        let captain = parse_captain(dto.captain)?.ok_or_else(|| http_response("400 Bad Request", "text/plain", "only a captain recommends"))?;
        Ok((parse_ticket(&dto.ticket)?, dto.body, captain))
    });
    match parsed {
        Ok((ticket, body, captain)) => relay(cmds, |reply| Command::Recommend { ticket, body, captain, reply }),
        Err(r) => r,
    }
}

fn parse_captain(captain: Option<String>) -> Result<Option<ConvoyKey>, String> {
    captain.as_deref().map(ConvoyKey::parse).transpose().map_err(|e| http_response("400 Bad Request", "text/plain", &e.to_string()))
}

/// A request's JSON body as `T`; `Err` is the 400 response.
fn parse_body<T: serde::de::DeserializeOwned>(request: &str) -> Result<T, String> {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    serde_json::from_str(body).map_err(|e| http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")))
}

/// A ticket draft off the wire, validated into `domain`; `Err` is the 400 response.
fn parse_draft(dto: wire::TicketNewCmd) -> Result<domain::TicketDraft, String> {
    let bad = |e: String| http_response("400 Bad Request", "text/plain", &e);
    let convoy = dto.convoy.as_deref().map(ConvoyKey::parse).transpose().map_err(|e| bad(e.to_string()))?;
    let blocked_by = dto.blocked_by.iter().map(|b| parse_ticket(b)).collect::<Result<Vec<_>, _>>()?;
    if dto.title.trim().is_empty() {
        return Err(bad("a ticket needs a title".into()));
    }
    let wire::TicketNewCmd { title, kind, description, labels, components, points, priority, fix_versions, .. } = dto;
    Ok(domain::TicketDraft { title, kind, description, convoy, blocked_by, labels, components, points, priority, fix_versions })
}

/// Relay a command to the writer and await its reply: 200 with the reply's text, 409 with the
/// writer's refusal.
fn relay(cmds: &Sender<Command>, cmd: impl FnOnce(Sender<Result<String, String>>) -> Command) -> String {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(cmd(reply_tx)).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(text)) => http_response("200 OK", "text/plain", &text),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /ticket-link` — add or remove a link between two tickets: "is blocked by", or "relates to".
fn handle_ticket_link(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::TicketLinkCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let (ticket, other) = match (parse_ticket(&dto.ticket), parse_ticket(&dto.other)) {
        (Ok(t), Ok(o)) => (t, o),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let link = match dto.link.as_str() {
        "blocked-by" => domain::TicketLink::BlockedBy,
        "relates" => domain::TicketLink::Relates,
        "duplicates" => domain::TicketLink::Duplicates,
        other => match other.strip_prefix("type:").map(str::trim).filter(|t| !t.is_empty()) {
            Some(name) => domain::TicketLink::Named(name.to_string()),
            None => return http_response("400 Bad Request", "text/plain", &format!("unknown link {other:?}: blocked-by, relates, duplicates or type:<name>")),
        },
    };
    if ticket == other {
        return http_response("400 Bad Request", "text/plain", "a ticket can't link to itself");
    }
    if link == domain::TicketLink::BlockedBy && dto.cog.as_deref() == Some(CrewKind::Boatswain.as_str()) {
        return http_response("403 Forbidden", "text/plain", "a boatswain sets no edge: its convoy's captain charts the order. Name the edge in your done report");
    }
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let captain = match dto.captain.as_deref().map(ConvoyKey::parse).transpose() {
        Ok(c) => c,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e.to_string()),
    };
    let lane = match captain {
        Some(convoy) => match dto.why.filter(|w| !w.trim().is_empty()) {
            Some(why) => Some(crate::scheduler::Lane { convoy, why }),
            None => return http_response("400 Bad Request", "text/plain", "an in-convoy edge says why (--why)"),
        },
        None => None,
    };
    if cmds.send(Command::LinkTicket { ticket, other, link, on: dto.on, lane, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /ticket-fields` — set a ticket's title, components, labels or story points.
fn handle_ticket_fields(request: &str, reader: &Reader) -> String {
    let parsed = parse_body::<wire::TicketFieldsCmd>(request).and_then(|dto| {
        let bad = |e: String| http_response("400 Bad Request", "text/plain", &e);
        let ticket = parse_ticket(&dto.ticket)?;
        let captain = dto.captain.as_deref().map(ConvoyKey::parse).transpose().map_err(|e| bad(e.to_string()))?;
        if dto.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return Err(bad("an empty title".into()));
        }
        let fields = domain::TicketFields {
            title: dto.title,
            components: dto.components,
            labels: dto.labels,
            points: dto.points,
            priority: dto.priority,
            fix_versions: dto.fix_versions,
        };
        if fields.is_empty() {
            return Err(bad("no field to set: --title, --component, --label, --points, --priority or --fix-version".into()));
        }
        Ok((ticket, fields, captain))
    });
    let (ticket, fields, captain) = match parsed {
        Ok(p) => p,
        Err(r) => return r,
    };
    // A captain sets fields only on its own convoy's tickets.
    let own = |l: &SqliteLedger| captain.as_ref().map_or(Ok(()), |c| crate::scheduler::in_convoy(l, c, &ticket));
    said(reader.ledger().and_then(|l| own(&l)).and_then(|()| reader.tracker.set_fields(&ticket, &fields)).map(|()| "ok".into()))
}

/// `POST /ticket-search` — the tickets a query, or every one of the terms, matches, in full (JSON);
/// with a convoy, only the ones the ledger holds in it.
fn handle_ticket_search(request: &str, reader: &Reader) -> String {
    let dto = match parse_body::<wire::TicketSearchCmd>(request) {
        Ok(dto) => dto,
        Err(r) => return r,
    };
    let terms: Vec<String> = dto.terms.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    let found = match (terms.is_empty(), dto.query.trim().is_empty()) {
        (false, _) => reader.tracker.search_terms(&terms),
        (true, false) => reader.tracker.search(&dto.query),
        (true, true) => return http_response("400 Bad Request", "text/plain", "an empty query"),
    };
    let Some(convoy) = dto.convoy.map(domain::ConvoyKey) else { return answer(found) };
    answer(found.and_then(|found| {
        let ledger = reader.ledger()?;
        let mut kept = Vec::new();
        for d in found {
            if TicketRepo::get(&ledger, &d.ticket.key)?.is_some_and(|t| t.convoy.as_ref() == Some(&convoy)) {
                kept.push(d);
            }
        }
        Ok(kept)
    }))
}

/// A forge or tracker write's answer: what it did, or the `409` its error is.
fn said(done: Result<String>) -> String {
    match done {
        Ok(text) => http_response("200 OK", "text/plain", &text),
        Err(e) => http_response("409 Conflict", "text/plain", &format!("{e:#}")),
    }
}

/// A read's answer: its JSON, or the `409` its error is.
fn answer<T: serde::Serialize>(read: Result<T>) -> String {
    match read {
        Ok(v) => http_response("200 OK", "application/json", &serde_json::to_string(&v).unwrap_or_default()),
        Err(e) => http_response("409 Conflict", "text/plain", &format!("{e:#}")),
    }
}

/// `POST /ticket-sprint` — move a ticket into the active sprint, or back to the backlog.
fn handle_ticket_sprint(request: &str, reader: &Reader) -> String {
    let (ticket, active) = match parse_body::<wire::TicketSprintCmd>(request).and_then(|dto| Ok((parse_ticket(&dto.ticket)?, dto.active))) {
        Ok(p) => p,
        Err(r) => return r,
    };
    said(reader.tracker.sprint(&ticket, active).map(|()| "ok".into()))
}

/// `POST /ticket-epic` — move a ticket under an epic in the tracker.
fn handle_ticket_epic(request: &str, cmds: &Sender<Command>) -> String {
    let parsed = parse_body::<wire::TicketEpicCmd>(request).and_then(|dto| {
        let epic = ConvoyKey::parse(&dto.epic).map_err(|e| http_response("400 Bad Request", "text/plain", &e.to_string()))?;
        Ok((parse_ticket(&dto.ticket)?, epic))
    });
    let (ticket, epic) = match parsed {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::SetEpic { ticket, epic, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /ticket-comment` — comment on a ticket.
fn handle_ticket_comment(request: &str, reader: &Reader) -> String {
    match parse_text(request) {
        Ok((ticket, dto)) => said(reader.tracker.comment(&ticket, &dto.body).map(|()| "ok".into())),
        Err(r) => r,
    }
}

/// `POST /ticket-edit` — replace a ticket's description. On the loop: a captain's edit (an amend)
/// records its event in the ledger.
fn handle_ticket_edit(request: &str, cmds: &Sender<Command>) -> String {
    let (ticket, dto) = match parse_text(request) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let amend = match dto.captain.as_deref().map(ConvoyKey::parse).transpose() {
        Ok(Some(captain)) => match dto.why.filter(|w| !w.trim().is_empty()) {
            Some(why) => Some(crate::scheduler::Amend { captain, why, case: dto.case.map(domain::CaseId) }),
            None => return http_response("400 Bad Request", "text/plain", "an in-convoy edit says why (--why)"),
        },
        Ok(None) => None,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e.to_string()),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let amendment = dto.amendment.map(domain::AmendmentId);
    if cmds.send(Command::EditTicket { ticket, description: dto.body, amend, amendment, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// A ticket-text request's ticket and body (never empty) — or the `400` to return.
fn parse_text(request: &str) -> Result<(TicketKey, wire::TicketTextCmd), String> {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::TicketTextCmd =
        serde_json::from_str(body).map_err(|e| http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")))?;
    let ticket = parse_ticket(&dto.ticket)?;
    if dto.body.trim().is_empty() {
        return Err(http_response("400 Bad Request", "text/plain", "an empty body"));
    }
    Ok((ticket, dto))
}

/// `POST /launch` — launch a ship: open the MR for the worktree's branch, reply with its URL.
fn handle_launch(request: &str, cmds: &Sender<Command>, deployment: &Deployment) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::LaunchCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match dto.ticket.as_deref().map(parse_ticket).transpose() {
        Ok(t) => t,
        Err(r) => return r,
    };
    let launch = crate::scheduler::Launch {
        ticket,
        worktree: dto.worktree,
        target: dto.target,
        default_branch: deployment.default_branch.clone(),
        title: dto.title,
        description: dto.description,
        draft: dto.draft,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Launch { launch, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(url)) => http_response("200 OK", "text/plain", &url),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `GET /settings` — relay a live-config read to the writer and return every lever's effective
/// value + source (`{key, value, source}[]`) as JSON. The `fleetc settings list` read.
fn handle_settings_list(cmds: &Sender<Command>) -> String {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::GetSettings { reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(levers)) => {
            let body = serde_json::to_string(&levers).unwrap_or_else(|_| "[]".into());
            http_response("200 OK", "application/json", &body)
        }
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /settings` — overwrite one live lever's value. The writer validates the key + type
/// authoritatively (shape check) before absorbing it.
fn handle_setting(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::SettingCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let cmd = Command::SetSetting { key: dto.key, value: dto.value, reply: reply_tx };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// Parse `?iid=N` from a request path.
fn parse_iid(path: &str) -> Option<i64> {
    path.split_once("?iid=")?.1.split('&').next()?.trim().parse().ok()
}

/// Which ticket-targeted hold a request is.
enum Hold {
    Anchor,
    Weigh,
    Sink,
}

/// `POST /anchor` | `/weigh` | `/sink` — parse the ticket command and relay to the writer. Anchor
/// drops the graceful hold; weigh lifts it; sink scuttles the cog (hard teardown, its own verb).
fn handle_hold(request: &str, cmds: &Sender<Command>, hold: Hold) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::CogTarget = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    // Validate + resolve the cog target (unknown cog / wrong key → a clear 400, never silent).
    let target = match ControlTarget::from_wire(dto) {
        Ok(t) => t,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let cmd = match hold {
        Hold::Anchor => Command::Anchor { target, reply: reply_tx },
        Hold::Weigh => Command::Weigh { target, reply: reply_tx },
        Hold::Sink => Command::Sink { target, reply: reply_tx },
    };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /send` — push an operator message into the target cog's tmux pane(s). Validates + resolves
/// the cog target (unknown cog / wrong key → a clear 400), then relays to the writer.
fn handle_send(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::SendMsg = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let target = match ControlTarget::from_wire(dto.target) {
        Ok(t) => t,
        Err(e) => return http_response("400 Bad Request", "text/plain", &e),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Send { target, message: dto.message, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /anchor-ticket` | `/weigh-ticket` — anchor or weigh everything on a ticket. The route
/// decides which; `/anchor-ticket` carries the `reason`, `/weigh-ticket` ignores it.
/// `POST /inspection` — record a verdict on a ticket's escalated cog (`fleetc inspection`).
fn handle_inspection(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::InspectionCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Some(verdict) = domain::Verdict::parse(&dto.verdict) else {
        return http_response("400 Bad Request", "text/plain", "verdict must be confirm or refute");
    };
    if dto.body.trim().is_empty() {
        return http_response("400 Bad Request", "text/plain", "a verdict needs its body");
    }
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Inspect { ticket, verdict, body: dto.body, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /ruling` — the operator's ruling on a ticket: on its confirmed escalation, or standing alone
/// (`fleetc ruling`).
fn handle_ruling(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::RulingCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let captain = match parse_captain(dto.captain) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let by = if captain.is_some() { Ruler::Captain } else { Ruler::Operator };
    let cmd = Command::Rule { ticket, question: dto.question, answer: dto.answer, by, captain, reply: reply_tx };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(text)) => http_response("200 OK", "text/plain", &text),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /memory` — set entries of the project's memory from the operator's TOML, or drop one
/// (`fleetc memory set` / `drop`). The TOML is parsed and checked whole here: a bad edit changes nothing.
fn handle_memory(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::MemoryCmd = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let cmd = match dto {
        wire::MemoryCmd::Set { toml } => {
            let memory: domain::Memory = match toml::from_str(&toml) {
                Ok(m) => m,
                Err(e) => return http_response("400 Bad Request", "text/plain", &format!("not the memory's format: {e}")),
            };
            if let Err(e) = memory.validate() {
                return http_response("400 Bad Request", "text/plain", &format!("{e:#}"));
            }
            Command::Remember { memory, reply: reply_tx }
        }
        wire::MemoryCmd::Drop { id } => Command::Forget { id, reply: reply_tx },
    };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(text)) => http_response("200 OK", "text/plain", &text),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// `POST /rework` — send a ticket back down the line to a builder (`fleetc rework`).
fn handle_rework(request: &str, cmds: &Sender<Command>) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::TicketRework = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let captain = match parse_captain(dto.captain) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if cmds.send(Command::Rework { ticket, hand: dto.hand, captain, reply: reply_tx }).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

fn handle_anchor_ticket(request: &str, cmds: &Sender<Command>, anchor: bool) -> String {
    let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
    let dto: wire::TicketAnchor = match serde_json::from_str(body) {
        Ok(d) => d,
        Err(e) => return http_response("400 Bad Request", "text/plain", &format!("bad json: {e}")),
    };
    let ticket = match parse_ticket(&dto.ticket) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let cmd = Command::AnchorTicket {
        ticket,
        anchor,
        reason: if anchor { dto.reason } else { None },
        not_ready: anchor && dto.not_ready,
        reply: reply_tx,
    };
    if cmds.send(cmd).is_err() {
        return http_response("503 Service Unavailable", "text/plain", "writer unavailable");
    }
    match reply_rx.recv() {
        Ok(Ok(())) => http_response("200 OK", "text/plain", "ok"),
        Ok(Err(e)) => http_response("409 Conflict", "text/plain", &e),
        Err(_) => http_response("503 Service Unavailable", "text/plain", "no reply from writer"),
    }
}

/// Pull `(method, path)` from the request line, e.g. `POST /status HTTP/1.1`.
fn parse_request_line(request: &str) -> (Option<String>, Option<String>) {
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    (parts.next().map(str::to_string), parts.next().map(str::to_string))
}

fn http_response(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn read_request_reads_a_body_that_spans_many_reads() {
        // A reader that hands back 100 bytes at a time, like a socket under a large write.
        struct Trickle(std::io::Cursor<Vec<u8>>);
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(100);
                self.0.read(&mut buf[..n])
            }
        }
        let body = "x".repeat(10_000);
        let raw = format!("POST /launch HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let got = read_request(&mut Trickle(std::io::Cursor::new(raw.clone().into_bytes()))).unwrap();
        assert_eq!(got, raw, "the whole body, not the first buffer");
    }

    #[test]
    fn a_boatswains_edge_is_refused_before_it_reaches_the_writer_and_a_relation_is_not() {
        let (cmds, rx) = std::sync::mpsc::channel();
        let post = |link: &str, cog: Option<&str>| {
            let dto = wire::TicketLinkCmd { ticket: "PROJ-1".into(), other: "PROJ-2".into(), link: link.into(), on: true, captain: None, why: None, cog: cog.map(Into::into) };
            let body = serde_json::to_string(&dto).unwrap();
            handle_ticket_link(&format!("POST /ticket-link HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()), &cmds)
        };
        let refused = post("blocked-by", Some("boatswain"));
        assert!(refused.starts_with("HTTP/1.1 403") && refused.contains("its convoy's captain charts the order"), "{refused}");
        assert!(rx.try_recv().is_err(), "nothing reached the writer");
        let writer = std::thread::spawn(move || match rx.recv().unwrap() {
            Command::LinkTicket { reply, .. } => reply.send(Ok(())).unwrap(),
            _ => panic!("a link"),
        });
        assert!(post("relates", Some("boatswain")).starts_with("HTTP/1.1 200"), "a relation is its own to add");
        writer.join().unwrap();
    }

    #[test]
    fn a_stalled_loop_refuses_a_write() {
        let (pulse, now) = (Pulse::default(), std::time::Duration::ZERO);
        assert!(busy(&pulse, now).is_none(), "an idle loop takes it");
        pulse.on("health check");
        let refused = busy(&pulse, now).unwrap();
        assert!(refused.starts_with("HTTP/1.1 503") && refused.contains("its health check has held the loop"), "{refused}");
        assert!(busy(&pulse, STALLED).is_none(), "not held long enough yet");
        pulse.off();
        assert!(busy(&pulse, now).is_none());
        assert_eq!((span(std::time::Duration::from_secs(45)), span(std::time::Duration::from_secs(190)), span(std::time::Duration::from_secs(137_000))), ("45s".into(), "3m 10s".into(), "38h 3m".into()));
    }

    /// A reader over the ledger at `ledger`, with adapters no test reaches the network through.
    fn reader(ledger: &str) -> Reader {
        Reader {
            ledger: ledger.into(),
            forge: Box::new(crate::gitlab::GlabForge::new("1", "PROJ")),
            tracker: Box::new(crate::filesystem::FsTracker::new(std::env::temp_dir().join("fleetd-test-no-tickets"), "PROJ", "me")),
        }
    }

    #[test]
    fn reads_and_forge_or_tracker_writes_are_answered_here_and_ledger_writes_go_to_the_loop() {
        let path = std::env::temp_dir().join(format!("fleetd-test-reads-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ledger = path.to_string_lossy().to_string();
        drop(SqliteLedger::open(&ledger).unwrap());
        let (snapshot, reader) = (Arc::new(Mutex::new(vec![])), reader(&ledger));
        let deployment = Deployment { project: "/wt/project".into(), default_branch: "origin/main".into(), stacks: true, provider_env: Default::default(), ci_retries: 1 };
        let (cmds, _writer) = std::sync::mpsc::channel();
        let route = |method, path: &str| off_loop_route(Some(method), Some(path), "", &snapshot, &deployment, &reader, &cmds);

        let packet = route("GET", "/packet?ticket=PROJ-1").unwrap();
        assert!(packet.starts_with("HTTP/1.1 200") && packet.contains(r#""order":null"#), "no scheduler needed: {packet}");
        assert!(route("GET", "/ticket?ticket=nope").unwrap().starts_with("HTTP/1.1 400"));
        assert!(route("GET", "/project").unwrap().ends_with("/wt/project"));
        for here in ["/reply", "/review-post", "/rereview", "/ticket-new", "/ticket-fields", "/ticket-sprint", "/ticket-comment"] {
            let refused = route("POST", here).expect(here);
            assert!(refused.starts_with("HTTP/1.1 400"), "{here} is answered here, its empty body refused: {refused}");
        }
        for ledger_write in ["/status", "/launch", "/arm", "/moor", "/ticket-edit", "/ticket-link", "/ticket-epic", "/propose", "/amend", "/amendment"] {
            assert!(route("POST", ledger_write).is_none(), "{ledger_write} goes to the loop");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_job_check_looks_at_other_red_open_mrs_newest_first_outside_its_own_stack() {
        use domain::{Approvals, Ship, ShipId, ShipSnapshot, ShipState};
        let db = SqliteLedger::in_memory().unwrap();
        let ticket = |key: &str| domain::Ticket {
            key: TicketKey(key.into()),
            convoy: None,
            held: false,
            created_at: "t".into(),
            blocked_by: vec![],
            title: None,
            assignee: None,
            status: Some(domain::TicketStatus::InQa),
            synced_at: None,
        };
        for key in ["PROJ-1", "PROJ-2", "PROJ-3", "PROJ-4", "PROJ-5"] {
            TicketRepo::upsert(&db, &ticket(key)).unwrap();
        }
        TicketRepo::set_blocked_by(&db, &TicketKey("PROJ-1".into()), &[TicketKey("PROJ-2".into())]).unwrap();
        let ship = |iid: i64, key: Option<&str>, state: ShipState, pipeline: domain::PipelineStatus| {
            let ship = Ship {
                id: ShipId(0),
                ticket: key.map(|k| TicketKey(k.into())),
                iid,
                url: "u".into(),
                target: "master".into(),
                source: format!("b{iid}"),
                pilot: "p".into(),
                created_at: "t".into(),
                ended_at: None,
                swept: None,
                reviewed: None,
                rounds: 0,
                trials: 0,
            };
            let id = ShipRepo::upsert(&db, &ship).unwrap();
            let snap = ShipSnapshot {
                ship: id,
                title: "T".into(),
                state,
                head_sha: "s".into(),
                has_conflicts: false,
                open_threads: 0,
                total_threads: 0,
                notes: 0,
                approvals: Approvals { current: 0, required: 0 },
                armed: false,
                on_merge_train: false,
                blocked_by: vec![],
                pipeline: Some(pipeline),
                merge_status: None,
                synced_at: "t".into(),
            };
            db.sync_snapshot(&snap).unwrap();
        };
        use domain::PipelineStatus::{Failed, Success};
        ship(10, Some("PROJ-1"), ShipState::Open, Failed); // the asker
        ship(11, Some("PROJ-2"), ShipState::Open, Failed); // what it waits on: its own stack
        ship(12, Some("PROJ-3"), ShipState::Draft, Failed);
        ship(13, None, ShipState::Open, Failed); // an ally's
        ship(14, Some("PROJ-4"), ShipState::Open, Success);
        ship(15, Some("PROJ-5"), ShipState::Merged, Failed);
        let iids: Vec<i64> = ci_job_candidates(&db, 10).unwrap().into_iter().map(|s| s.iid).collect();
        assert_eq!(iids, [13, 12]);
    }

    #[test]
    fn a_terms_search_keeps_only_the_named_convoys_tickets() {
        let tag = format!("fleetd-test-terms-{}", std::process::id());
        let (path, tickets) = (std::env::temp_dir().join(format!("{tag}.db")), std::env::temp_dir().join(&tag));
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&tickets).unwrap();
        for key in ["PROJ-1", "PROJ-2"] {
            std::fs::write(tickets.join(format!("{key}.md")), "---\ntitle: audit RUSTSEC bump\ntype: task\nstatus: todo\n---\n").unwrap();
        }
        let ledger = path.to_string_lossy().to_string();
        let db = SqliteLedger::open(&ledger).unwrap();
        let in_tender = domain::Ticket {
            key: TicketKey("PROJ-1".into()),
            convoy: Some(ConvoyKey("PROJ-100".into())),
            held: false,
            created_at: "t".into(),
            blocked_by: vec![],
            title: None,
            assignee: None,
            status: Some(domain::TicketStatus::Todo),
            synced_at: None,
        };
        TicketRepo::upsert(&db, &in_tender).unwrap();
        drop(db);
        let reader = Reader { tracker: Box::new(crate::filesystem::FsTracker::new(&tickets, "PROJ", "me")), ..reader(&ledger) };
        let (snapshot, deployment) = (Arc::new(Mutex::new(vec![])), Deployment { project: "/p".into(), default_branch: "origin/main".into(), stacks: true, provider_env: Default::default(), ci_retries: 1 });
        let (cmds, _writer) = std::sync::mpsc::channel();
        let search = |body: &str| off_loop_route(Some("POST"), Some("/ticket-search"), &format!("POST /ticket-search HTTP/1.1\r\n\r\n{body}"), &snapshot, &deployment, &reader, &cmds).unwrap();
        let both = search(r#"{"terms":["audit","rustsec"]}"#);
        assert!(both.contains("PROJ-1") && both.contains("PROJ-2"), "{both}");
        let tender = search(r#"{"terms":["audit","rustsec"],"convoy":"PROJ-100"}"#);
        assert!(tender.contains("PROJ-1") && !tender.contains("PROJ-2"), "{tender}");
        assert!(search(r#"{"terms":["  "]}"#).starts_with("HTTP/1.1 400"), "a blank term is no query");
        let _ = (std::fs::remove_file(&path), std::fs::remove_dir_all(&tickets));
    }

    #[test]
    fn http_response_has_status_type_and_length() {
        let r = http_response("200 OK", "application/json", "[]");
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r.contains("Content-Type: application/json\r\n"));
        assert!(r.contains("Content-Length: 2\r\n"));
        assert!(r.ends_with("\r\n\r\n[]"));
    }

    #[test]
    fn parse_request_line_extracts_method_and_path() {
        let (m, p) = parse_request_line("POST /status HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!((m.as_deref(), p.as_deref()), (Some("POST"), Some("/status")));
        assert_eq!(parse_request_line(""), (None, None));
    }

    /// Spawn `serve` on a temp socket, waiting for the file to appear. Returns the path.
    fn spawn_server(snapshot: Snapshot, cmds: Sender<Command>, tag: &str) -> String {
        let sock = format!("/tmp/fleetd-test-{}-{tag}.sock", std::process::id());
        let (sock2, stacks) = (sock.clone(), tag != "nostack");
        std::thread::spawn(move || {
            let provider_env = [("admiral".to_string(), "AWS_REGION=us-west-2 CLAUDE_CODE_USE_BEDROCK=1 ".to_string())].into();
            let deployment =
                Deployment { project: "/wt/project".into(), default_branch: "origin/main".into(), stacks, provider_env, ci_retries: 1 };
            let _ = serve(&sock2, snapshot, cmds, deployment, reader("/nonexistent/ledger.db"), Pulse::default());
        });
        for _ in 0..100 {
            if std::path::Path::new(&sock).exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        sock
    }

    #[test]
    fn a_live_socket_refuses_a_second_fleetd_but_a_stale_file_does_not() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let sock = spawn_server(Arc::new(Mutex::new(vec![])), tx, "guard");
        assert!(refuse_if_running(&sock).unwrap_err().to_string().contains("already running"));
        let stale = format!("/tmp/fleetd-test-{}-stale.sock", std::process::id());
        // A leftover file nobody answers on. (Not a bound-then-dropped listener: on macOS a process
        // another test spawns mid-bind can inherit the socket and keep it answering.)
        std::fs::write(&stale, b"").unwrap();
        assert!(refuse_if_running(&stale).is_ok());
        let _ = std::fs::remove_file(&stale);
    }

    fn roundtrip(sock: &str, req: &[u8]) -> String {
        let mut c = UnixStream::connect(sock).expect("connect");
        c.write_all(req).unwrap();
        let mut resp = String::new();
        c.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn serves_context_and_404s_unknown_paths() {
        let snapshot: Snapshot = Arc::new(Mutex::new(Vec::new())); // empty → "[]"
        let (tx, _rx) = std::sync::mpsc::channel();
        let sock = spawn_server(snapshot, tx, "ctx");

        let resp = roundtrip(&sock, b"GET /context HTTP/1.1\r\n\r\n");
        assert!(resp.contains("200 OK"), "resp: {resp}");
        assert!(resp.contains("application/json"));

        // the project checkout path, served from startup config (no writer round-trip)
        let proj = roundtrip(&sock, b"GET /project HTTP/1.1\r\n\r\n");
        assert!(proj.contains("200 OK") && proj.ends_with("\r\n\r\n/wt/project"), "resp: {proj}");

        // a cog kind's launch env, served from startup config too
        let env = roundtrip(&sock, b"GET /settings-env?kind=admiral HTTP/1.1\r\n\r\n");
        assert!(env.ends_with("\r\n\r\nAWS_REGION=us-west-2 CLAUDE_CODE_USE_BEDROCK=1 "), "resp: {env}");
        let bad = roundtrip(&sock, b"GET /settings-env?kind=pirate HTTP/1.1\r\n\r\n");
        assert!(bad.contains("400 Bad Request"), "resp: {bad}");
        assert!(resp.trim_end().ends_with("[]"));

        let resp = roundtrip(&sock, b"GET /nope HTTP/1.1\r\n\r\n");
        assert!(resp.contains("404 Not Found"), "resp: {resp}");

        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn post_status_validates_then_relays_to_the_writer() {
        let snapshot: Snapshot = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        // Fake writer: accept any RecordStatus and reply Ok.
        std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::RecordStatus { reply, .. } => { let _ = reply.send(Ok("ok".into())); }
                    Command::Dispatch { reply, .. }
                    | Command::LaunchHand { reply, .. }
                    | Command::CloseConvoy { reply, .. }
                    | Command::Anchor { reply, .. }
                    | Command::Weigh { reply, .. }
                    | Command::Sink { reply, .. }
                    | Command::Send { reply, .. }
                    | Command::AnchorTicket { reply, .. }
                    | Command::Rework { reply, .. }
                    | Command::Inspect { reply, .. }
                    | Command::SetSetting { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::GetSettings { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::Launch { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::Propose { reply, .. }
                    | Command::AcceptProposal { reply, .. }
                    | Command::AddToConvoy { reply, .. }
                    | Command::OpenConvoy { reply, .. }
                    | Command::Decommission { reply, .. }
                    | Command::Recall { reply, .. }
                    | Command::RemoveFromConvoy { reply, .. }
                    | Command::Rule { reply, .. }
                    | Command::Recommend { reply, .. }
                    | Command::Remember { reply, .. }
                    | Command::Forget { reply, .. }
                    | Command::FileAmendment { reply, .. }
                    | Command::SettleAmendment { reply, .. }
                    | Command::DropProposal { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::LinkTicket { reply, .. }
                    | Command::EditTicket { reply, .. }
                    | Command::SetEpic { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::Arm { reply, .. } | Command::Moor { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::RecordOutcomes { .. } => {}
                }
            }
        });
        let sock = spawn_server(snapshot, tx, "status");

        // A valid report is relayed and acked.
        let body = r#"{"cog":"worker","ticket":"PROJ-1","state":"concluded","last_action":null}"#;
        let req = format!("POST /status HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        assert!(roundtrip(&sock, req.as_bytes()).contains("200 OK"));

        // An invalid state for the cog is rejected at the edge (never reaches the writer).
        let bad = r#"{"cog":"worker","ticket":"PROJ-1","state":"finishing","last_action":null}"#;
        let req = format!("POST /status HTTP/1.1\r\nContent-Length: {}\r\n\r\n{bad}", bad.len());
        assert!(roundtrip(&sock, req.as_bytes()).contains("400 Bad Request"));

        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn post_dispatch_relays_the_order_to_the_writer() {
        let snapshot: Snapshot = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        let (seen_tx, seen) = std::sync::mpsc::channel::<String>(); // each relayed order's fork_from
        std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::Dispatch { order, reply } => {
                        let _ = seen_tx.send(order.fork_from);
                        let _ = reply.send(Ok(()));
                    }
                    Command::RecordStatus { reply, .. } => { let _ = reply.send(Ok("ok".into())); }
                    Command::LaunchHand { reply, .. }
                    | Command::CloseConvoy { reply, .. }
                    | Command::Anchor { reply, .. }
                    | Command::Weigh { reply, .. }
                    | Command::Sink { reply, .. }
                    | Command::Send { reply, .. }
                    | Command::AnchorTicket { reply, .. }
                    | Command::Rework { reply, .. }
                    | Command::Inspect { reply, .. }
                    | Command::SetSetting { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::GetSettings { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::Launch { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::Propose { reply, .. }
                    | Command::AcceptProposal { reply, .. }
                    | Command::AddToConvoy { reply, .. }
                    | Command::OpenConvoy { reply, .. }
                    | Command::Decommission { reply, .. }
                    | Command::Recall { reply, .. }
                    | Command::RemoveFromConvoy { reply, .. }
                    | Command::Rule { reply, .. }
                    | Command::Recommend { reply, .. }
                    | Command::Remember { reply, .. }
                    | Command::Forget { reply, .. }
                    | Command::FileAmendment { reply, .. }
                    | Command::SettleAmendment { reply, .. }
                    | Command::DropProposal { reply, .. } => { let _ = reply.send(Err("n/a".into())); }
                    Command::LinkTicket { reply, .. }
                    | Command::EditTicket { reply, .. }
                    | Command::SetEpic { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::Arm { reply, .. } | Command::Moor { reply, .. } => { let _ = reply.send(Ok(())); }
                    Command::RecordOutcomes { .. } => {}
                }
            }
        });
        let sock = spawn_server(snapshot, tx, "dispatch");

        let body = r#"{"ticket":"PROJ-1","auto_impl":true,"fork_from":"origin/master","ac_summary":"do it","park_at":null}"#;
        let req = format!("POST /dispatch HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        assert!(roundtrip(&sock, req.as_bytes()).contains("200 OK"));
        assert_eq!(seen.recv().unwrap(), "origin/master", "an explicit fork is kept");

        // No fork_from on the wire → the deployment's default branch.
        let body = r#"{"ticket":"PROJ-1","auto_impl":true,"ac_summary":"do it","park_at":null}"#;
        let req = format!("POST /dispatch HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        assert!(roundtrip(&sock, req.as_bytes()).contains("200 OK"));
        assert_eq!(seen.recv().unwrap(), "origin/main", "an unset fork inherits the deployment's");

        // Malformed JSON is rejected at the edge.
        let req = "POST /dispatch HTTP/1.1\r\nContent-Length: 3\r\n\r\n{ x";
        assert!(roundtrip(&sock, req.as_bytes()).contains("400 Bad Request"));

        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn post_propose_relays_the_draft_and_rejects_a_bad_key_at_the_edge() {
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        std::thread::spawn(move || {
            for cmd in rx {
                if let Command::Propose { from, proposed, reply } = cmd {
                    let what = match proposed {
                        domain::Proposed::New(d) => d.title,
                        domain::Proposed::Existing { ticket, .. } => ticket.0,
                    };
                    let _ = reply.send(Ok(format!("{}:{what}", from.map(|k| k.0).unwrap_or_default())));
                }
            }
        });
        let sock = spawn_server(Arc::new(Mutex::new(Vec::new())), tx, "propose");
        let post = |body: &str| {
            let req = format!("POST /propose HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            roundtrip(&sock, req.as_bytes())
        };
        let ok = post(r#"{"from_ticket":"PROJ-1","proposed":{"new":{"title":"Fix X","kind":"bug","description":"…"}}}"#);
        assert!(ok.contains("200 OK") && ok.ends_with("PROJ-1:Fix X"), "resp: {ok}");
        let ok = post(r#"{"from_ticket":"PROJ-1","proposed":{"existing":{"ticket":"PROJ-7","why":"blocks the merge"}}}"#);
        assert!(ok.contains("200 OK") && ok.ends_with("PROJ-1:PROJ-7"), "resp: {ok}");
        assert!(post(r#"{"from_ticket":"nope","proposed":{"new":{"title":"Fix X","kind":"bug","description":"…"}}}"#).contains("400"));
        assert!(post(r#"{"proposed":{"new":{"title":" ","kind":"bug","description":"…"}}}"#).contains("400"));
        assert!(post(r#"{"proposed":{"existing":{"ticket":"PROJ-7","why":" "}}}"#).contains("400"));
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn post_memory_relays_a_whole_edit_and_rejects_a_bad_one_at_the_edge() {
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::Remember { memory, reply } => { let _ = reply.send(Ok(format!("set {}", memory.refused[0].id))); }
                    Command::Forget { id, reply } => { let _ = reply.send(Ok(format!("dropped {id}"))); }
                    _ => {}
                }
            }
        });
        let sock = spawn_server(Arc::new(Mutex::new(Vec::new())), tx, "memory");
        let post = |cmd: &wire::MemoryCmd| {
            let body = serde_json::to_string(cmd).unwrap();
            roundtrip(&sock, format!("POST /memory HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
        };
        let set = |toml: &str| post(&wire::MemoryCmd::Set { toml: toml.into() });
        let entry = "[[refused]]\nid = \"batch\"\nwhat = \"a batch create\"\nwhy = \"one at a time\"\nruling = \"operator\"\n";
        assert!(set(entry).ends_with("set batch"));
        assert!(post(&wire::MemoryCmd::Drop { id: "batch".into() }).ends_with("dropped batch"));
        for (bad, why) in [
            ("[[refused]\n", "not TOML"),
            (&format!("{entry}{entry}") as &str, "an id twice"),
            (&entry.replace("one at a time", " "), "an empty why"),
            (&entry.replace("ruling = \"operator\"\n", ""), "no ruling"),
            (&format!("{entry}owner = \"x\"\n"), "an unknown field"),
            (&entry.replace("[[refused]]", "[[refuse]]"), "an unknown table"),
        ] {
            assert!(set(bad).contains("400"), "{why}");
        }
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn a_forge_that_cant_stack_rejects_a_non_default_fork() {
        let snapshot: Snapshot = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        std::thread::spawn(move || {
            for cmd in rx {
                if let Command::Dispatch { reply, .. } = cmd {
                    let _ = reply.send(Ok(()));
                }
            }
        });
        let sock = spawn_server(snapshot, tx, "nostack");
        let post = |fork: &str| {
            let body = format!(r#"{{"ticket":"PROJ-2","auto_impl":true,{fork}"ac_summary":"do it","park_at":null}}"#);
            roundtrip(&sock, format!("POST /dispatch HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
        };
        let stacked = post(r#""fork_from":"origin/chore/PROJ-1-parent","#);
        assert!(stacked.contains("400 Bad Request") && stacked.contains("can't stack"), "resp: {stacked}");
        assert!(post(r#""fork_from":"main","#).contains("200 OK"), "the default branch, origin/ or not");
        assert!(post("").contains("200 OK"), "no fork_from → the default branch");
        let _ = std::fs::remove_file(&sock);
    }


    #[test]
    fn a_job_is_retried_up_to_ci_retries_times_on_one_head() {
        let runs = |n| std::collections::BTreeMap::from([("integration".to_string(), n), ("lint".to_string(), 1)]);
        assert_eq!(spent(&runs(1), 1), None, "its first failure: retry it");
        assert_eq!(spent(&runs(2), 1).as_deref(), Some("integration failed 2 times on this head, past ci_retries = 1: not retried"));
        assert_eq!(spent(&runs(2), 2), None);
    }
}
