//! fleetc — the fleet client CLI (PLAN §2.1): the sanctioned write path. Verbs are
//! validated locally (fail-fast), serialized to `wire` DTOs, and POSTed to `fleetd`
//! (the single writer) over its UDS. This increment ships `status` — the ported
//! status-drop channel that replaces `snapshot_write`.

use anyhow::{anyhow, bail, Result};
use domain::{CogState, CrewKind};

fn main() {
    if let Err(e) = run() {
        eprintln!("fleetc: {e}");
        std::process::exit(1);
    }
}

/// The fleet project this invocation talks to — the one enclosing the cwd, or `-C <dir>`'s.
/// Resolved once in `run` (before any verb), so every socket + ledger read agrees.
static PROJECT: std::sync::OnceLock<project::Project> = std::sync::OnceLock::new();

fn project_dir() -> &'static project::Project {
    PROJECT.get().expect("the project is resolved before any verb runs")
}

/// The project's fleetd socket.
fn socket() -> String {
    project_dir().socket()
}

/// fleetc's usage: a header, then one line per verb form (`fleetc <verb> …`).
const USAGE: &str = "usage: fleetc [-C <project-dir>] <verb> …   (the project: the cwd's, or -C's — nearest folder with a fleet.toml; in a cog, an omitted ticket / --iid / --convoy is its own)\n  \
     (convoy keys: a convoy's <KEY> is its epic's key, its number, #N — `fleetc convoy list` shows both — or `tender`, the standing convoy for fleet-wide fixes)\n  \
     fleetc status   --cog <kind> [--ticket <KEY-N>|--convoy <KEY>] --state <state> [--last-action <text>]\n  \
     fleetc dispatch --ticket <KEY-N> --ac <summary> [--hand] [--fork-from <ref>] [--worktree <path>] [--park-at <where>]\n  \
     fleetc hand     [--worktree <path>]   (ticketless operator-driven hand in a worktree; defaults to cwd)\n  \
     fleetc convoy   open <KEY> [--title <text>] [--plan <file|->] [--goal <KEY-N>] [--standing] [--delegation on|off] | close [<KEY>]   (the plan ties its tickets together; the goal proves its outcome, and its critical path is all it waits on; standing: fleet-wide work, never delivered; delegation: its captain rules each confirmed escalation, referring to you only what has no way out; a convoy with a goal, under way and not standing, has a navigator, which keeps its critical path groomed; re-opening keeps what you leave out; a teammate's ticket in the epic is an ally: never dispatched, still a blocker)\n  \
     fleetc convoy   add <KEY> <KEY-N> [--hand] | remove <KEY> <KEY-N>   (a ticket joins the convoy — its only one, for a hand with --hand — or an added one leaves; only one that's yours or nobody's, assigned to you: a teammate's is refused NOT-OURS)\n  \
     fleetc convoy   list | plan [<KEY>] [--history]   (the active convoys + their open tickets | a convoy's plan; --history: each change as a diff)\n  \
     fleetc anchor   <KEY-N> [--reason <why>] [--not-ready]   (hold everything on it: off the frontier, its cogs stopped, its MR disarmed + drafted; --not-ready: a captain's Ready check failed it, and a boatswain is convened to groom it)\n  \
     fleetc anchor   --convoy <KEY> | --cog lookout   (a convoy: its captain, so nothing new is dispatched, and every open ticket in it, as above; lookout: every one)\n  \
     fleetc weigh    <KEY-N> | --convoy <KEY> | --cog lookout   (release what anchor held; a convoy: its captain and the tickets its anchor held)\n  \
     fleetc moor     <KEY-N>   (keep its MR sailing — rebased, reviews answered, CI fixed — but never armed: you merge it)\n  \
     fleetc unmoor   <KEY-N>   (cast it off: the next sweep arms it)\n  \
     fleetc sink     --cog <kind> [--ticket <KEY-N>|--convoy <KEY>|--iid <N>]   (scuttle — hard teardown)\n  \
     fleetc send     --cog <kind> [--ticket <KEY-N>|--convoy <KEY>|--iid <N>] <message>   (message into the cog's pane)\n  \
     fleetc rework   <KEY-N> [--hand]   (its ACs changed: back to a worker — or a hand — in its worktree, on its MR)\n  \
     fleetc rounds   <KEY-N>   (its open MR's review rounds: the sailor sweeps on it so far)\n  \
     fleetc inspection <KEY-N> [--verdict confirm|refute --body <text|->]   (the latest verdict on its cog's escalation; with --verdict, record one — /fleet-inspect)\n  \
     fleetc escalations [--key <KEY-N>] [--case <N>]   (the project's standing rulings, then the cases of KEY's convoy, newest first: escalation → verdict → recommendation → ruling; a cog reads only its own convoy's, before it escalates)\n  \
     fleetc ruling   <KEY-N> --question <text> --answer <text|->   (the operator's ruling, or a delegated convoy's captain's: on the ticket's confirmed escalation, or on its own; recorded, then sent to the worker or sailor on it; refused while the escalation awaits its inspection)\n  \
     fleetc recommend <KEY-N> --body <text|->   (a captain's recommendation on its convoy's confirmed escalation it doesn't rule: kept on the case for the operator; the latest stands)\n  \
     fleetc memory   [refused | rulings] | set --file <path|-> | drop <id>   (the project's memory, as TOML: what no MR may build, and the standing rulings; set adds or updates entries by id, drop retires one — the operator's)\n  \
     fleetc decommission <KEY-N> --reason <why> [--yes]   (withdraw it for good: close its MR, cancel it with the reason, reap its cogs + worktree)\n  \
     fleetc recall   <KEY-N> --reason <why> [--weigh] [--yes]   (forget the fleet's work on it, refused unless it's dispatched, claimed by you and its MRs yours: close its MR, keep its branch as recalled/<iid>/<branch>, end its cogs, discard its worktree; back to the backlog, anchored, or with --weigh dispatched again once its blockers clear)\n  \
     fleetc packet   [<KEY-N>]        (the cog's work-packet: order + ship + ticket)\n  \
     fleetc context  [--convoy <KEY>] [--format table]   (a captain's convoy slice)\n  \
     fleetc plan                       (fleetd's latest reconcile plan — the parity lens)\n  \
     fleetc transcript --cog <kind> [--ticket <KEY-N>|--convoy <KEY>] [--open]   (resolve a cog's transcript)\n  \
     fleetc review   [--iid <N>]       (an MR's fresh review surface: open threads + floating notes)\n  \
     fleetc reply    [--iid <N>] --thread <id> --body <text|-> [--resolve] [--disposition <fixed|already_satisfied|refuted|declined|blocked|deferred> [--deferred-to <KEY-N>]]   (answer a review thread; a sailor says how it settled it, and fleetd prefixes the reply and records it)\n  \
     fleetc rereview [--iid <N>] --user <username>   (re-request the review of a reviewer holding a change request; else nothing)\n  \
     fleetc ship     [--iid <N>]       (one MR, ours or an ally's: ship + snapshot + fetch ref, as JSON)\n  \
     fleetc crossings [--iid <N>] [--brief]   (the MR beside our open tickets: shared paths + folders, and each ticket's text unless --brief, as JSON)\n  \
     fleetc diff     --iid <N> --path <file>   (one MR's diff of one file)\n  \
     fleetc review-post [--iid <N>] --body <text|-> [--approve | --unapprove | --thread --severity <must_fix|should_fix|nit|held> | --request-changes] [--findings <sev>=<n>,…]   (post one review comment, approving if clean, withdrawing that approval, or requesting changes on a refused match; or open one review thread, one finding; --findings: a summary's counts)\n  \
     fleetc rebase   [--iid <N>]       (server-side rebase an MR)\n  \
     fleetc ci       [--iid <N>] [--job <name>]   (the MR's CI: status + each failed job's log excerpt, as JSON; --job: is that job's failure fleet-wide — the same job on up to 15 other open red MRs, newest first, stopping at 2 that fail it too, each with its first failure line)\n  \
     fleetc retry-ci [--iid <N>]       (re-run the MR's failed CI jobs)\n  \
     fleetc arm      [<KEY-N>]        (arm the ticket's MR to merge once green; refused while held, moored or blocked)\n  \
     fleetc ticket   [<KEY-N>] [--where]    (a ticket's full text; --where: its URL or file path)\n  \
     fleetc ticket   new --title <t> --type <story|bug|task|epic> [--convoy <KEY>] [--blocked-by <KEY-N>]… [--component <c>]… [--label <l>]… [--points <N>] [--priority <p>] [--fix-version <v>]… [--body <text>|-]   (prints the new key)\n  \
     fleetc ticket   search <query> | --terms <term>… [--convoy <KEY>] [--full]   (the tickets it matches, one line each, or in full; Jira: the query is JQL; --terms: the open tickets whose title or description holds every term, a hyphen read as a space — the duplicate check)\n  \
     fleetc ticket   block|unblock <KEY-N> --by <KEY-N> [--why <text>]   (add or remove an 'is blocked by' edge; unblock: never a cog; a captain or navigator says why, commented on the ticket)\n  \
     fleetc ticket   relate|unrelate <KEY-N> --to <KEY-N>   (add or remove a 'relates to' link, both ways; the fleet never acts on it)\n  \
     fleetc ticket   duplicate|unduplicate <KEY-N> --of <KEY-N>   (mark the first a duplicate of the second, or stop)\n  \
     fleetc ticket   link|unlink <KEY-N> --to <KEY-N> --type <name>   (a link of the tracker's own type, e.g. Jira's \"Work item split\": the first <its outward verb> the second)\n  \
     fleetc ticket   epic <KEY-N> <EPIC>   (move the ticket under an epic in the tracker; its convoy is `convoy add`'s; never a cog)\n  \
     fleetc ticket   sprint|backlog <KEY-N>   (move the ticket into the active sprint, or back to the backlog; never a cog)\n  \
     fleetc ticket   edit [<KEY-N>] [--body <text|->] [--title <t>] [--component <c>]… [--label <l>]… [--points <N>] [--priority <p>] [--fix-version <v>]… [--why <text>] [--case <N>] [--amendment <N>]   (--body replaces the description, whole: read it first; --amendment: the edit applies that amendment; --component and --fix-version replace the set, --label adds; a captain: its convoy's tickets, with why)\n  \
     fleetc ticket   comment [<KEY-N>] --body <text|->   (comment on the ticket)\n  \
     fleetc propose  --title <t> --type <type> [--convoy <KEY>] [--blocked-by <KEY-N>]… [--body <text>|-]   (a cog: file a new ticket labelled fleet-proposed; prints its id + key)\n  \
     fleetc propose  --existing <KEY-N> --why <text> [--convoy <KEY>]   (a cog: propose taking on an existing ticket)\n  \
     fleetc propose  --amend <KEY-N> --threads <id>[,<id>…] --body <text|->   (a sailor: ask its convoy's captain to edit another ticket for a reviewer's threads, the exact edit in the body; a newer ask replaces the open one)\n  \
     fleetc amendments [--ticket <KEY-N> | --convoy <KEY> | --all]   (the amendments asked from a ticket, or from a convoy's tickets: open, referred, applied, refused; a cog's own by default)\n  \
     fleetc amendment refuse|refer|applied <N> --why <text>   (a captain: refuse one, its why sent back to the threads, or refer it to the operator; the operator refuses; apply one with ticket edit --amendment, or mark it applied with no description edit: an edge, or a ticket at the tracker's size cap)\n  \
     fleetc proposal [<id> | --convoy <KEY> | accept <id> [--convoy <KEY>] | drop <id>] [--why <text>]   (the open proposals; --convoy: those bound for it or raised from its tickets; one in full; a navigator settles its convoy's, with why; accept — official, into --convoy; drop — a proposed ticket is cancelled)\n  \
     fleetc launch   --title <t> --body <text> [--ticket <KEY-N>] [--target <branch>] [--draft] [--worktree <path>]   (open the MR for the worktree's branch; prints its URL)\n  \
     fleetc settings [list | set <key> <value> | env <kind>]   (live config levers, no restart; each cog's provider, read-only; env: the env a cog kind launches with)\n  \
     fleetc project                   (the project checkout's path, from fleet.toml)\n  \
     fleetc cost     [--since <RFC3339>]\n  \
     fleetc ledger   [<sql> | --full]  (read the project's ledger: one query as a table, every table, or a sqlite3 shell; read-only)\n  \
     fleetc export   <file>            (snapshot the project's ledger into <file>; safe while fleetd runs)\n  \
     fleetc import   <file>            (restore a ledger snapshot; fleetd must be stopped)";

/// One verb's usage — every form of it, under the header — for `fleetc <verb> --help`.
fn verb_usage(verb: &str) -> Option<String> {
    let mut lines = USAGE.lines();
    let header = lines.next()?;
    let forms: Vec<&str> = lines.filter(|l| l.split_whitespace().nth(1) == Some(verb)).collect();
    (!forms.is_empty()).then(|| format!("{header}\n{}", forms.join("\n")))
}

fn run() -> Result<()> {
    let (dir, args) = project::parse_args(std::env::args().skip(1).collect())?;
    // `--help` / `-h` anywhere after a verb: its usage (no project needed).
    if let Some(usage) = args.split_first().and_then(|(verb, rest)| {
        rest.iter().any(|a| a == "--help" || a == "-h").then(|| verb_usage(verb).unwrap_or_else(|| USAGE.into()))
    }) {
        println!("{usage}");
        return Ok(());
    }
    if !args.is_empty() {
        PROJECT.set(project::Project::find(dir.as_deref())?).expect("set once");
    }
    match args.first().map(String::as_str) {
        Some("status") => status(&args[1..]),
        Some("dispatch") => dispatch(&args[1..]),
        Some("hand") => hand(&args[1..]),
        Some("convoy") => convoy(&args[1..]),
        Some("anchor") => anchor(&args[1..]),
        Some("weigh") => weigh(&args[1..]),
        Some("sink") => sink(&args[1..]),
        Some("send") => send(&args[1..]),
        Some("decommission") => decommission(&args[1..]),
        Some("recall") => recall(&args[1..]),
        Some("inspection") => inspection(&args[1..]),
        Some("escalations") => escalations(&args[1..]),
        Some("ruling") => ruling(&args[1..]),
        Some("recommend") => recommend(&args[1..]),
        Some("memory") => memory(&args[1..]),
        Some("rework") => rework(&args[1..]),
        Some("rounds") => rounds(&args[1..]),
        Some("packet") => packet(&args[1..]),
        Some("context") => context(&args[1..]),
        Some("plan") => plan(&args[1..]),
        Some("transcript") => transcript(&args[1..]),
        Some("review") => review(&args[1..]),
        Some("rebase") => rebase(&args[1..]),
        Some("ci") => ci(&args[1..]),
        Some("reply") => reply(&args[1..]),
        Some("rereview") => rereview(&args[1..]),
        Some("ship") => ship(&args[1..]),
        Some("crossings") => crossings(&args[1..]),
        Some("diff") => diff(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("ledger") => read_ledger(&args[1..]),
        Some("import") => import(&args[1..]),
        Some("review-post") => review_post(&args[1..]),
        Some("retry-ci") => retry_ci(&args[1..]),
        Some("launch") => launch(&args[1..]),
        Some("ticket") => ticket(&args[1..]),
        Some("propose") => propose(&args[1..]),
        Some("proposal") => proposal(&args[1..]),
        Some("amendments") => amendments(&args[1..]),
        Some("amendment") => amendment(&args[1..]),
        Some("arm") => arm(&args[1..]),
        Some("moor") => moor(&args[1..], true),
        Some("unmoor") => moor(&args[1..], false),
        Some("settings") => settings(&args[1..]),
        Some("project") => project(),
        Some("cost") => cost(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// `fleetc status` — report a crew member's state. The per-cog enum is the lint: an
/// invalid cog/state fails HERE, before anything touches the wire.
fn status(args: &[String]) -> Result<()> {
    let (mut cog, mut ticket, mut convoy, mut state, mut last_action) = (None, None, None, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--cog" => cog = Some(take()?),
            "--ticket" => ticket = Some(take()?),
            "--convoy" => convoy = Some(take()?),
            "--state" => state = Some(take()?),
            "--last-action" => last_action = Some(take()?),
            other => bail!("unknown flag: {other}"),
        }
    }
    let cog = cog.ok_or_else(|| anyhow!("--cog required"))?;
    let state = state.ok_or_else(|| anyhow!("--state required"))?;
    let kind = CrewKind::parse(&cog).ok_or_else(|| anyhow!("invalid --cog: {cog}"))?;
    // The cog's own key fills in: a captain's convoy, a ticketed cog's ticket, a lookout's MR.
    let (ticket, convoy, iid) = match kind {
        CrewKind::Captain | CrewKind::Navigator => (ticket, convoy.or_else(|| own("FLEET_CONVOY")), None),
        CrewKind::Lookout => (ticket, convoy, own("FLEET_SHIP").and_then(|s| s.parse().ok())),
        _ => (ticket.or_else(|| own("FLEET_TICKET")), convoy, None),
    };
    let target = wire::CogTarget { cog: kind.as_str().into(), ticket, convoy, iid };
    validate_cog_target(&target, "status")?;
    let parsed = CogState::parse(kind, &state)
        .ok_or_else(|| anyhow!("invalid state '{state}' for cog '{cog}': one of {}", CogState::names(kind).join(", ")))?;

    // An escalation's reply says what it did to the cog's case: print it, so the cog knows to wait.
    let report = wire::StatusReport { target, state: parsed.as_str().into(), last_action };
    let (code, resp) = wire::post_json(&socket(), "/status", &report)?;
    if code != 200 {
        bail!("fleetd rejected the request ({code}): {resp}");
    }
    if resp != "ok" {
        println!("{resp}");
    }
    Ok(())
}

/// `fleetc dispatch` — submit an order intent (the dispatch packet) to the queue, for
/// reconcile to spawn. Defaults: a worker.
fn dispatch(args: &[String]) -> Result<()> {
    let (mut ticket, mut ac, mut fork_from, mut park_at, mut worktree) = (None, None, None, None, None);
    let mut auto_impl = true;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--ticket" => ticket = Some(take()?),
            "--ac" => ac = Some(take()?),
            "--fork-from" => fork_from = Some(take()?),
            "--worktree" => worktree = Some(take()?),
            "--park-at" => park_at = Some(take()?),
            "--hand" => auto_impl = false,   // operator-driven, not a worker
            other => bail!("unknown flag: {other}"),
        }
    }
    let ticket = ticket_key(&ticket.ok_or_else(|| anyhow!("--ticket required"))?, "dispatch")?;
    // A worker implements against its AC (the goal); a hand is operator-driven with no
    // autonomous goal, so --ac is optional for --hand — default it to a legible sentinel.
    let ac_summary = match (ac, auto_impl) {
        (Some(s), _) => s,
        (None, false) => "operator-driven — no autonomous goal".into(),
        (None, true) => bail!("--ac <summary> required (a worker needs a goal; use --hand for an operator-driven cog)"),
    };

    submit("/dispatch", &wire::DispatchOrder {
        ticket,
        auto_impl,
        fork_from,
        ac_summary,
        park_at,
        worktree_path: worktree,
    })
}

/// `fleetc hand [--worktree <path>]` — launch a TICKETLESS operator-driven hand in a worktree
/// (defaults to the current dir). No ticket, no order — a tracked scratch cog, distinct from the
/// ticketed `dispatch --hand`. You drive it; reconcile leaves it alone.
fn hand(args: &[String]) -> Result<()> {
    let mut worktree = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--worktree" => worktree = Some(take()?),
            other => bail!("unknown flag: {other}"),
        }
    }
    let worktree_path = match worktree {
        Some(w) => w,
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    submit("/hand", &wire::HandLaunch { worktree_path })
}

/// `fleetc convoy open <KEY> [--title <t>] [--plan <file|->] [--goal <KEY-N>] [--standing] [--delegation on|off]` —
/// the operator opens a convoy (→ a captain gets staffed); `--standing`: one for fleet-wide work, never
/// delivered; `--delegation`: its captain rules its confirmed escalations, or the operator again.
/// `fleetc convoy close <KEY>` — the captain's "all delivered" sign-off (→ reconcile reaps the captain
/// next tick), or the operator retiring a standing one. `fleetc convoy add|remove <KEY> <KEY-N>` — a ticket joins the
/// convoy beyond its epic's children (one convoy per ticket), or an added one leaves; `add --hand`
/// marks it for a hand (without: for a worker).
fn on_off(v: &str, flag: &str) -> Result<bool> {
    match v {
        "on" => Ok(true),
        "off" => Ok(false),
        v => bail!("{flag} takes on or off, not {v}"),
    }
}

fn convoy(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("open") => {
            let (mut key, mut title, mut plan, mut goal, mut standing, mut delegation) = (None, None, None, None, false, None);
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{a} needs a value"));
                match a.as_str() {
                    "--title" => title = Some(take()?),
                    "--plan" => plan = Some(plan_text(&take()?)?),
                    "--goal" => goal = Some(ticket_key(&take()?, "convoy open --goal")?),
                    "--standing" => standing = true,
                    "--delegation" => delegation = Some(on_off(&take()?, "--delegation")?),
                    other => key = Some(other.to_string()),
                }
            }
            let key = convoy_key(&key.ok_or_else(|| anyhow!("convoy open needs <KEY>"))?, "convoy open")?;
            post_and_print("/convoy-open", &wire::ConvoyCmd { key, title, plan, goal, standing, delegation, captain: false })
        }
        Some("close") => {
            let key = args.get(1).cloned().or_else(|| own("FLEET_CONVOY")).ok_or_else(|| anyhow!("convoy close needs <KEY>"))?;
            let key = convoy_key(&key, "convoy close")?;
            let captain = captain_convoy().is_some();
            submit("/convoy-close", &wire::ConvoyCmd { key, title: None, plan: None, goal: None, standing: false, delegation: None, captain })
        }
        Some(verb @ ("add" | "remove")) => {
            let hand = verb == "add" && args.iter().any(|a| a == "--hand");
            let rest: Vec<&String> = args[1..].iter().filter(|a| !(hand && *a == "--hand")).collect();
            let [convoy, ticket] = rest[..] else { bail!("usage: fleetc convoy add <KEY> <KEY-N> [--hand] | remove <KEY> <KEY-N>") };
            let what = format!("convoy {verb}");
            let cmd = wire::ConvoyMemberCmd { convoy: convoy_key(convoy, &what)?, ticket: ticket_key(ticket, &what)?, hand };
            post_and_print(&format!("/convoy-{verb}"), &cmd)
        }
        Some("list") => convoy_list(),
        Some("plan") => {
            let history = args.iter().any(|a| a == "--history");
            let key = args[1..].iter().find(|a| *a != "--history").cloned().or_else(|| own("FLEET_CONVOY"));
            convoy_plan(&convoy_key(&key.ok_or_else(|| anyhow!("convoy plan needs <KEY>"))?, "convoy plan")?, history)
        }
        _ => bail!("usage: fleetc convoy open <KEY> [--title <text>] [--plan <file|->] [--goal <KEY-N>] [--standing] [--delegation on|off] | close [<KEY>] | add <KEY> <KEY-N> [--hand] | remove <KEY> <KEY-N> | list | plan [<KEY>] [--history]"),
    }
}

/// `fleetc convoy list` — the active convoys, each with its open tickets (status, open MR's branch,
/// title): what the fleet is building now. Reads the ledger read-only (like `plan`).
fn convoy_list() -> Result<()> {
    use domain::ports::{ConvoyRepo, ShipRepo, TicketRepo};
    let ledger = ledger::SqliteLedger::open_readonly(&project_dir().ledger())?;
    let (board, armada) = (TicketRepo::board(&ledger)?, ShipRepo::armada(&ledger)?);
    let convoys: Vec<ConvoyRow> = ConvoyRepo::active(&ledger)?
        .into_iter()
        .map(|c| {
            let open = board.iter().filter(|t| t.convoy.as_ref() == Some(&c.key) && !matches!(t.status, Some(domain::TicketStatus::Done | domain::TicketStatus::Cancelled)));
            let tickets = open
                .map(|t| {
                    let branch = armada.iter().find(|s| s.ticket.as_ref() == Some(&t.key) && s.ended_at.is_none()).map(|s| s.source.clone());
                    (t.key.0.clone(), t.status.map_or("-", |s| s.as_str()).to_string(), branch, t.title.clone().unwrap_or_default())
                })
                .collect();
            let title = c.title.unwrap_or_default();
            let marks: String = [(c.standing, " (standing)"), (c.delegation, " (delegated)"), (c.goal.is_some() && !c.standing && c.anchored_at.is_none(), " (navigated)")].iter().filter(|(on, _)| *on).map(|(_, m)| *m).collect();
            (c.no, c.key.0, format!("{title}{marks}"), tickets)
        })
        .collect();
    print!("{}", render_convoy_list(&convoys));
    Ok(())
}

/// A convoy for `convoy list`: number, key, title, open tickets (key, status, branch, title).
type ConvoyRow = (i64, String, String, Vec<(String, String, Option<String>, String)>);

fn render_convoy_list(convoys: &[ConvoyRow]) -> String {
    if convoys.is_empty() {
        return "no active convoys\n".into();
    }
    let mut out = String::new();
    for (no, key, title, tickets) in convoys {
        out += &if *no > 0 { format!("#{no} {key}  {title}\n") } else { format!("{key}  {title}\n") };
        for (t, status, branch, title) in tickets {
            out += &format!("  {t:<12} {status:<12} {:<40} {title}\n", branch.as_deref().unwrap_or("-"));
        }
    }
    out
}

/// `fleetc convoy plan <KEY> [--history]` — the convoy's plan; `--history`: how it diverged, as
/// first set, then each change as a unified diff against the one before. Reads the ledger read-only.
fn convoy_plan(key: &str, history: bool) -> Result<()> {
    use domain::ports::EventLog;
    let ledger = ledger::SqliteLedger::open_readonly(&project_dir().ledger())?;
    let convoy = domain::ConvoyKey(key.to_string());
    if !history {
        match domain::ports::ConvoyRepo::plan(&ledger, &convoy)? {
            Some(plan) => println!("{plan}"),
            None => println!("{key}: no plan set"),
        }
        return Ok(());
    }
    let events = ledger.plan_history(&convoy)?;
    let versions: Vec<_> = events.iter().map(|e| (e.created_at.as_str(), e.payload["plan"].as_str())).collect();
    print!("{}", render_plan_history(key, &versions));
    Ok(())
}

/// Render a plan's versions (`None`: cleared), oldest first: the first whole, each later one a diff.
fn render_plan_history(key: &str, versions: &[(&str, Option<&str>)]) -> String {
    if versions.is_empty() {
        return format!("{key}: no plan set\n");
    }
    let mut out = String::new();
    let mut prev = "";
    for (i, (at, plan)) in versions.iter().enumerate() {
        let body = plan.unwrap_or_default();
        match (i, plan) {
            (_, None) => out.push_str(&format!("── {at}  cleared\n")),
            (0, _) => out.push_str(&format!("── {at}  set\n{body}\n")),
            _ => out.push_str(&format!(
                "── {at}  changed\n{}",
                similar::TextDiff::from_lines(prev, body).unified_diff().context_radius(2)
            )),
        }
        prev = body;
    }
    out
}

/// A convoy plan's text: the file at `path`, or stdin for `-`. An empty plan is a mistake, not "none".
fn plan_text(path: &str) -> Result<String> {
    let text = match path {
        "-" => body_text(path.into())?,
        _ => std::fs::read_to_string(path).map_err(|e| anyhow!("--plan {path}: {e}"))?,
    };
    if text.trim().is_empty() {
        bail!("--plan {path} is empty — omit --plan for no plan");
    }
    Ok(text)
}

/// `fleetc anchor <KEY-N> [--reason <why>]` — hold everything on the ticket, whatever its stage: off
/// the frontier, its live cogs stopped (they checkpoint), its open MR disarmed + drafted. `--cog
/// captain --convoy <KEY>` / `--cog lookout` anchor a ticketless cog. To tear a cog down, `sink`.
fn anchor(args: &[String]) -> Result<()> {
    match args.first() {
        Some(key) if !key.starts_with('-') => {
            let (mut reason, mut not_ready) = (None, false);
            let mut it = args[1..].iter();
            while let Some(flag) = it.next() {
                match (flag.as_str(), it.clone().next()) {
                    ("--reason", Some(why)) => {
                        reason = Some(why.clone());
                        it.next();
                    }
                    ("--not-ready", _) => not_ready = true,
                    _ => bail!("usage: fleetc anchor <KEY-N> [--reason <why>] [--not-ready]"),
                }
            }
            submit("/anchor-ticket", &wire::TicketAnchor { ticket: ticket_key(key, "anchor")?, reason, not_ready })
        }
        _ => submit("/anchor", &ticketless_target(args, "anchor")?),
    }
}

/// `fleetc weigh <KEY-N>` — weigh anchor (get under way): release all `anchor` held. `--cog captain
/// --convoy <KEY>` / `--cog lookout` for a ticketless cog.
fn weigh(args: &[String]) -> Result<()> {
    match args {
        [key] if !key.starts_with('-') => {
            submit("/weigh-ticket", &wire::TicketAnchor { ticket: ticket_key(key, "weigh")?, reason: None, not_ready: false })
        }
        _ => submit("/weigh", &ticketless_target(args, "weigh")?),
    }
}

/// A `--cog` target for anchor/weigh: a ticketed cog is anchored through its ticket, never alone. A
/// convoy (`--convoy <KEY>`, no `--cog`) is its captain's target: anchoring it holds the captain and
/// every open ticket in it.
fn ticketless_target(args: &[String], verb: &str) -> Result<wire::CogTarget> {
    let convoy_only = !args.iter().any(|a| a == "--cog") && args.iter().any(|a| a == "--convoy");
    let args: Vec<String> = if convoy_only { ["--cog".into(), "captain".into()].into_iter().chain(args.iter().cloned()).collect() } else { args.to_vec() };
    let target = require_cog_target(&args, verb)?;
    if target.ticket.is_some() {
        bail!("{verb} the ticket, which holds its cog too: fleetc {verb} <KEY-N>");
    }
    if target.iid.is_some() {
        bail!("{verb} holds every lookout: drop --iid (fleetc sink --cog lookout --iid <N> ends one)");
    }
    Ok(target)
}

/// `fleetc sink --cog <kind> [--ticket|--convoy|--iid]` — scuttle the cog: a deliberate, destructive
/// teardown (end the session + kill the tmux). Its own verb — sinking a ship is not casual.
fn sink(args: &[String]) -> Result<()> {
    submit("/sink", &require_cog_target(args, "sink")?)
}

/// `fleetc rework <KEY-N> [--hand]` — send a ticket whose ACs changed back down the line: fleetd
/// sinks its cogs, drafts its MR, and launches a worker in its worktree once its blockers are Done
/// (moving it back to To Do), or a hand at once. The operator's call, or a delegated convoy's
/// captain's on its own tickets — never another cog's.
fn rework(args: &[String]) -> Result<()> {
    if below_captain() {
        bail!("a cog doesn't rework tickets — escalate, and the operator decides");
    }
    let (key, hand) = match args {
        [key] => (key, false),
        [key, flag] if flag == "--hand" => (key, true),
        _ => bail!("usage: fleetc rework <KEY-N> [--hand]"),
    };
    submit("/rework", &wire::TicketRework { ticket: ticket_key(key, "rework")?, hand, captain: captain_convoy() })
}

/// `fleetc rounds <KEY-N>` — the review rounds (sailor sweeps) on the ticket's open MR.
fn rounds(args: &[String]) -> Result<()> {
    use domain::ports::ShipRepo;
    let [key] = args else { bail!("usage: fleetc rounds <KEY-N>") };
    let ticket = ticket_key(key, "rounds")?;
    let ledger = ledger::SqliteLedger::open_readonly(&project_dir().ledger())?;
    let ship = ShipRepo::armada(&ledger)?
        .into_iter()
        .find(|s| s.ticket.as_ref().is_some_and(|t| t.0 == ticket) && s.ended_at.is_none())
        .ok_or_else(|| anyhow!("{ticket} has no open MR"))?;
    println!("!{} {} rounds", ship.iid, ship.rounds);
    Ok(())
}

/// `fleetc inspection <KEY-N> [--verdict confirm|refute --body <text|->]` — the latest verdict on
/// the escalation of the ticket's cog, or, with `--verdict`, record one against its current
/// escalation. A captain, the admiral or the operator judges; a ticket's own cog can't.
fn inspection(args: &[String]) -> Result<()> {
    let usage = "usage: fleetc inspection <KEY-N> [--verdict confirm|refute --body <text|->]";
    let ticket = ticket_key(args.first().ok_or_else(|| anyhow!("{usage}"))?, "inspection")?;
    match &args[1..] {
        [] => print_inspection(&ticket),
        [v, verdict, b, body] if v == "--verdict" && b == "--body" => {
            if own("FLEET_TICKET").is_some() || own("FLEET_SHIP").is_some() {
                bail!("a cog doesn't judge escalations — a captain or the admiral does (/fleet-inspect)");
            }
            let body = body_text(body.clone())?;
            submit("/inspection", &wire::InspectionCmd { ticket, verdict: verdict.clone(), body })
        }
        _ => bail!("{usage}"),
    }
}

/// The ticket's latest inspection, read off the ledger: its verdict, when, and its text.
fn print_inspection(ticket: &str) -> Result<()> {
    use domain::ports::{InspectionRepo, SessionRepo};
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    let mut latest: Option<domain::Inspection> = None;
    for s in SessionRepo::for_ticket(&ledger, &domain::TicketKey(ticket.to_string()))? {
        if let Some(i) = ledger.inspection(&s.id)? {
            if latest.as_ref().is_none_or(|l| i.inspected_at > l.inspected_at) {
                latest = Some(i);
            }
        }
    }
    let i = latest.ok_or_else(|| anyhow!("{ticket} has no inspection yet"))?;
    println!("{} · {}\n\n{}", i.verdict.as_str().to_uppercase(), i.inspected_at, i.body.trim_end());
    Ok(())
}

/// `fleetc escalations [--key <KEY-N>] [--case <N>]` — the project's standing rulings, then the
/// cases of KEY's convoy, newest first: each escalation, its verdict and its ruling, the precedent
/// a cog reads before it escalates. A cog reads only its own convoy's (an omitted key is its own ticket, a captain's its convoy); `--case` shows one
/// in full. Read off the ledger.
fn escalations(args: &[String]) -> Result<()> {
    use domain::ports::{CaseRepo, TicketRepo};
    use domain::{CaseId, ConvoyKey, TicketKey};
    let (mut key, mut case) = (None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--key" => key = Some(TicketKey(ticket_key(&take()?, "escalations")?)),
            "--case" => case = Some(CaseId(take()?.trim_start_matches('#').parse().map_err(|_| anyhow!("--case takes a case number"))?)),
            _ => bail!("usage: fleetc escalations [--key <KEY-N>] [--case <N>]"),
        }
    }
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    let convoy_of = |k: &TicketKey| -> Result<Option<ConvoyKey>> { Ok(TicketRepo::get(&ledger, k)?.and_then(|t| t.convoy)) };
    // A cog's scope: its ticket's convoy (the ticket alone, outside any), or a captain's convoy.
    let own_ticket = own("FLEET_TICKET").map(TicketKey);
    let scope = match (&own_ticket, own("FLEET_CONVOY")) {
        (Some(t), _) => Some((convoy_of(t)?, Some(t.clone()))),
        (None, Some(c)) => Some((Some(ConvoyKey(c)), None)),
        (None, None) if own("FLEET_SHIP").is_some() => bail!("a lookout reads escalations only as an inspector, in its captain's session"),
        (None, None) => None,
    };
    let in_scope = |convoy: &Option<ConvoyKey>, ticket: &TicketKey| match &scope {
        None => true,
        Some((Some(c), _)) => convoy.as_ref() == Some(c),
        Some((None, t)) => convoy.is_none() && t.as_ref() == Some(ticket),
    };
    let outside = |what: String| match &scope {
        Some((Some(c), _)) => anyhow!("{what} is outside your convoy {}: a cog reads only its own convoy's escalations", c.0),
        _ => anyhow!("{what} isn't yours: outside a convoy, a cog reads only its own ticket's escalations"),
    };
    if let Some(id) = case {
        let c = ledger.case(&id)?.ok_or_else(|| anyhow!("no case #{}", id.0))?;
        if !in_scope(&c.convoy, &c.ticket) {
            return Err(outside(format!("case #{}", id.0)));
        }
        print!("{}", render_case(&c, ledger.verdict(&id)?.as_ref(), true));
        return Ok(());
    }
    let (convoy, ticket) = match (key, &scope) {
        (Some(k), _) => (convoy_of(&k)?, k),
        (None, Some((convoy, Some(t)))) => (convoy.clone(), t.clone()),
        (None, Some((Some(c), None))) => (Some(c.clone()), TicketKey(String::new())),
        _ => bail!("usage: fleetc escalations --key <KEY-N> | --case <N>"),
    };
    if !in_scope(&convoy, &ticket) {
        return Err(outside(ticket.0));
    }
    // The standing rulings answer before any case, in every convoy.
    let rulings = domain::Memory { rulings: domain::ports::MemoryRepo::memory(&ledger)?.rulings, ..Default::default() };
    println!("{}", render_memory(&rulings, Part::Rulings)?);
    let cases = ledger.cases(convoy.as_ref(), &ticket)?;
    if cases.is_empty() {
        match &convoy {
            Some(c) => println!("no escalations in convoy {} yet", c.0),
            None => println!("no escalations on {} yet", ticket.0),
        }
    }
    for c in &cases {
        print!("{}", render_case(c, ledger.verdict(&c.id)?.as_ref(), false));
    }
    Ok(())
}

/// One case as text: a facts line, then what was asked, the verdict and the ruling — each on a line,
/// or, `full`, each in full (the verdict's whole template).
fn render_case(c: &domain::Case, verdict: Option<&domain::Inspection>, full: bool) -> String {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut facts = vec![format!("case #{}", c.id.0), c.ticket.0.clone()];
    facts.extend(c.cog.map(|k| k.as_str().to_string()));
    facts.push(c.outcome(verdict.map(|v| v.verdict)).to_string());
    facts.push(format!("raised {}", c.raised_at));
    if c.reports > 1 {
        facts.push(format!("{} reports", c.reports));
    }
    if full {
        facts.extend(c.settled_at.as_ref().map(|at| format!("settled {at}")));
    }
    let mut out = format!("{}\n", facts.join(" · "));
    if full {
        if c.session.is_some() {
            out.push_str(&format!("\nasked:\n{}\n", c.question.trim_end()));
        }
        if let Some(v) = verdict {
            out.push_str(&format!("\nverdict ({}, {}):\n{}\n", v.verdict.as_str().to_uppercase(), v.inspected_at, v.body.trim_end()));
        }
        if let Some(r) = &c.recommendation {
            out.push_str(&format!("\nrecommendation ({}, the captain's):\n{}\n", r.recommended_at, r.body.trim_end()));
        }
        if let Some(r) = &c.ruling {
            let by = ruler_of(r.by).map(|who| format!(", the {who}'s")).unwrap_or_default();
            out.push_str(&format!("\nruling ({}{by}):\nQ: {}\nA: {}\n", r.ruled_at, r.question.trim_end(), r.answer.trim_end()));
        }
        return out;
    }
    if c.session.is_some() {
        out.push_str(&format!("  asked:   {}\n", flat(&c.question)));
    }
    if let Some(v) = verdict {
        out.push_str(&format!("  verdict: {}\n", flat(v.headline())));
        if let (domain::Verdict::Refute, Some(way)) = (v.verdict, v.recommendation()) {
            out.push_str(&format!("  way out: {}\n", flat(way)));
        }
        if let (domain::Verdict::Confirm, Some(prepared)) = (v.verdict, v.prepared()) {
            out.push_str(&format!("  prepared: {}\n", flat(&prepared)));
        }
    }
    if let Some(r) = &c.recommendation {
        out.push_str(&format!("  recommends: {}\n", flat(&r.body)));
    }
    if let Some(r) = &c.ruling {
        let by = ruler_of(r.by).map(|who| format!(" ({who}'s)")).unwrap_or_default();
        out.push_str(&format!("  ruling{by}:  {} → {}\n", flat(&r.question), flat(&r.answer)));
    }
    out
}

fn ruler_of(by: domain::Ruler) -> Option<&'static str> {
    (by != domain::Ruler::Operator).then(|| by.as_str())
}

/// `fleetc ruling <KEY-N> --question <text> --answer <text|->` — the operator's ruling on a ticket:
/// fleetd records it on the ticket's confirmed escalation, or on its own with none, then sends it to
/// the worker or sailor on the ticket, so no ruling reaches a cog unrecorded. Refused while the
/// escalation awaits its inspection. `--question` is the question in general terms, so a later case
/// can cite it. The operator's call, or a delegated convoy's captain's on its own tickets (then the
/// captain's own); never another cog's.
fn ruling(args: &[String]) -> Result<()> {
    if below_captain() {
        bail!("a cog doesn't rule — it escalates, and the operator rules");
    }
    let usage = "usage: fleetc ruling <KEY-N> --question <text> --answer <text|->";
    let ticket = ticket_key(args.first().ok_or_else(|| anyhow!("{usage}"))?, "ruling")?;
    let (mut question, mut answer) = (None, None);
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--question" => question = Some(take()?),
            "--answer" => answer = Some(body_text(take()?)?),
            _ => bail!("{usage}"),
        }
    }
    let (Some(question), Some(answer)) = (question, answer) else { bail!("{usage}") };
    post_and_print("/ruling", &wire::RulingCmd { ticket, question, answer, captain: captain_convoy() })
}

fn recommend(args: &[String]) -> Result<()> {
    let usage = "usage: fleetc recommend <KEY-N> --body <text|->";
    let Some(captain) = captain_convoy() else { bail!("only a captain recommends: the operator rules (fleetc ruling)") };
    let [key, flag, body] = args else { bail!("{usage}") };
    if flag != "--body" {
        bail!("{usage}");
    }
    post_and_print("/recommend", &wire::RecommendCmd { ticket: ticket_key(key, "recommend")?, body: body_text(body.clone())?, captain: Some(captain) })
}

/// `fleetc memory [refused | rulings] | set --file <path|-> | drop <id>` — the project's memory: the
/// operator's standing decisions, kept by fleetd in the ledger. Printed as the TOML it's written in
/// (all of it, or one part), so an edit is print, change, set. `set` adds or updates its entries by
/// id, all or none; `drop` retires one. Anyone reads it; the operator writes it, never a cog.
fn memory(args: &[String]) -> Result<()> {
    let usage = "usage: fleetc memory [refused | rulings] | set --file <path|-> | drop <id>";
    let write = |cmd: wire::MemoryCmd| {
        if in_cog() {
            bail!("a cog doesn't write the memory — propose it, or escalate, and the operator writes it");
        }
        post_and_print("/memory", &cmd)
    };
    let read = |part: Part| -> Result<()> {
        let db = project_dir().ledger();
        let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
        print!("{}", render_memory(&domain::ports::MemoryRepo::memory(&ledger)?, part)?);
        Ok(())
    };
    match args {
        [] => read(Part::All),
        [p] if p == "refused" => read(Part::Refused),
        [p] if p == "rulings" => read(Part::Rulings),
        [set, f, path] if set == "set" && f == "--file" => {
            let toml = if path == "-" { body_text(path.clone())? } else { std::fs::read_to_string(path).map_err(|e| anyhow!("{path}: {e}"))? };
            write(wire::MemoryCmd::Set { toml })
        }
        [drop, id] if drop == "drop" => write(wire::MemoryCmd::Drop { id: id.clone() }),
        _ => bail!("{usage}"),
    }
}

/// Which part of the memory to print.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    All,
    Refused,
    Rulings,
}

/// The memory as the TOML it's written in, each part under a comment saying what it is, so a reader
/// (a lookout, a stuck cog) needs nothing else, and the print sets back as it is.
fn render_memory(m: &domain::Memory, part: Part) -> Result<String> {
    let mut out = Vec::new();
    if part != Part::Rulings {
        let refused = domain::Memory { refused: m.refused.clone(), ..Default::default() };
        let head = "# Refused: what no MR may build, ours or an ally's. Every lookout refuses a match, by intent.";
        out.push(if refused.refused.is_empty() { format!("{head}\n# Nothing is refused.\n") } else { format!("{head}\n\n{}", toml::to_string_pretty(&refused)?) });
    }
    if part != Part::Refused {
        let rulings = domain::Memory { rulings: m.rulings.clone(), ..Default::default() };
        let head = "# Standing rulings: how every cog answers a situation that keeps coming back, before any case.";
        out.push(if rulings.rulings.is_empty() { format!("{head}\n# None yet.\n") } else { format!("{head}\n\n{}", toml::to_string_pretty(&rulings)?) });
    }
    Ok(out.join("\n"))
}

/// `fleetc decommission <KEY-N> --reason <why> [--yes]` — withdraw a ticket from the fleet for good:
/// fleetd closes its open MR (noting why), comments the reason on the ticket and cancels it, then
/// reaps its cogs, worktree and order. The operator's call — a cog can't — and it asks first, showing
/// what will go, unless `--yes`. fleetd refuses once its MR has merged.
fn decommission(args: &[String]) -> Result<()> {
    withdraw(args, "decommission")
}

/// `fleetc recall <KEY-N> --reason <why> [--weigh] [--yes]` — take a ticket off the line and forget its
/// work, without cancelling it: fleetd closes its open MR (noting why; its branch kept on the forge as
/// `recalled/<iid>/<branch>`, for the next attempt to read),
/// ends its cogs, discards its worktree and order, and returns it to the backlog (To Do, unassigned,
/// out of the sprint, the reason commented), anchored until it's weighed. `--weigh` weighs it at once
/// (any hold on it too): dispatched too early, it goes again once its blockers clear. The operator's
/// call; it asks first, showing what will go, unless `--yes`.
fn recall(args: &[String]) -> Result<()> {
    withdraw(args, "recall")
}

/// Decommission or recall a ticket (`verb`): the same flags, a preview to confirm, then fleetd acts.
fn withdraw(args: &[String], verb: &str) -> Result<()> {
    if in_cog() {
        bail!("a cog doesn't {verb} tickets — the operator does (propose it instead)");
    }
    let recall = verb == "recall";
    let usage = format!("usage: fleetc {verb} <KEY-N> --reason <why> {}[--yes]", if recall { "[--weigh] " } else { "" });
    let ticket = ticket_key(args.first().ok_or_else(|| anyhow!("{usage}"))?, verb)?;
    let (mut reason, mut weigh, mut yes) = (None, false, false);
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--reason" => reason = Some(it.next().cloned().ok_or_else(|| anyhow!("--reason needs a value"))?),
            "--weigh" if recall => weigh = true,
            "--yes" => yes = true,
            other => bail!("unknown flag {other:?} — {usage}"),
        }
    }
    let reason = reason.filter(|r| !r.trim().is_empty()).ok_or_else(|| anyhow!("{verb} needs --reason <why> — it goes on the ticket"))?;
    if !yes {
        eprint!("{}Proceed? [y/N] ", withdraw_preview(&ticket, verb, weigh)?);
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            bail!("not {}", if recall { "recalled" } else { "decommissioned" });
        }
    }
    post_and_print(&format!("/{verb}"), &wire::DecommissionCmd { ticket, reason, weigh })
}

/// What a decommission or a recall takes down, read off the ledger: its open MRs, its live cogs, its
/// worktree, and where the ticket ends up (a recall `weigh`ed: unanchored).
fn withdraw_preview(ticket: &str, verb: &str, weigh: bool) -> Result<String> {
    use domain::ports::{OrderRepo, SessionRepo, ShipRepo};
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    let key = domain::TicketKey(ticket.to_string());
    let recall = verb == "recall";
    let mut out = if recall { format!("recall {ticket} — its work forgotten:\n") } else { format!("decommission {ticket} — for good:\n") };
    for ship in ShipRepo::armada(&ledger)?.into_iter().filter(|s| s.ticket.as_ref() == Some(&key)) {
        out += &format!("  close !{} (disarmed first, the reason noted on it)\n", ship.iid);
        if recall && !ship.source.is_empty() {
            out += &format!("  keep its branch {} on the forge as recalled/{}/{}\n", ship.source, ship.iid, ship.source);
        }
    }
    for s in SessionRepo::for_ticket(&ledger, &key)?.into_iter().filter(|s| s.ended_at.is_none()) {
        out += &format!("  end {} (its tmux too)\n", s.tmux_session);
    }
    if let Some(wt) = OrderRepo::get(&ledger, &key)?.and_then(|o| o.worktree_path) {
        out += &if recall {
            format!("  discard the worktree {wt} and its local branch, uncommitted work and all; retire the order\n")
        } else {
            format!("  remove the worktree {wt} and its local branch, retire the order\n")
        };
    }
    out += &if recall {
        let then = if weigh { "weigh it: dispatched again once its blockers clear" } else { "anchor it until you weigh it" };
        format!("  move {ticket} to To Do, unassigned, out of the sprint, the reason commented; {then}\n")
    } else {
        format!("  comment the reason on {ticket}, then move it to Cancelled\n")
    };
    Ok(out)
}

/// `fleetc packet <KEY-N>` — read the cog's composed work-packet (order + ship + snapshot +
/// ticket) from fleetd and print it as JSON. The sailor's boot read; also handy for an operator.
fn packet(args: &[String]) -> Result<()> {
    let ticket = ticket_or_own(args, "packet")?;
    let socket = socket();
    let (code, body) = wire::get_json(&socket, &format!("/packet?ticket={ticket}"))?;
    if code == 200 {
        println!("{body}");
        Ok(())
    } else {
        bail!("fleetd ({code}): {body}")
    }
}

/// `fleetc context --convoy <KEY> [--format table]` — read a captain's convoy slice (each ticket
/// with `ready`/`dispatched`). JSON by default (what the captain parses); `--format table` renders
/// a human view for an operator.
fn context(args: &[String]) -> Result<()> {
    let (mut convoy, mut table) = (None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--convoy" => convoy = Some(it.next().cloned().ok_or_else(|| anyhow!("--convoy needs a value"))?),
            "--format" => {
                table = it.next().map(|f| f == "table").unwrap_or(false);
            }
            other => bail!("unknown flag: {other}"),
        }
    }
    let convoy = convoy_key(&convoy.or_else(|| own("FLEET_CONVOY")).ok_or_else(|| anyhow!("context needs --convoy <KEY>"))?, "context")?;
    let socket = socket();
    let (code, body) = wire::get_json(&socket, &format!("/context?convoy={convoy}"))?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    if table {
        print!("{}", render_convoy_table(&body)?);
    } else {
        println!("{body}");
    }
    Ok(())
}

/// Render a `ConvoyView` JSON as a human table (generic — no domain dependency).
fn render_convoy_table(json: &str) -> Result<String> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let tickets = v.get("tickets").and_then(|t| t.as_array()).ok_or_else(|| anyhow!("no tickets in view"))?;
    let cell = |t: &serde_json::Value, k: &str| -> String {
        match t.get(k) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Null) | None => "-".into(),
            Some(other) => other.to_string(),
        }
    };
    let waiting = |t: &serde_json::Value| -> String {
        let keys: Vec<&str> = t["waiting_on"].as_array().into_iter().flatten().filter_map(|k| k.as_str()).collect();
        if let Some(who) = t["ally"].as_str() {
            return format!("ally, {who}");
        }
        match (keys.is_empty(), t["held"].as_str()) {
            (_, Some(reason)) => format!("held{}", if reason.is_empty() { String::new() } else { format!(": {reason}") }),
            (false, None) => format!("blocked by {}", keys.join(", ")),
            (true, None) => String::new(),
        }
    };
    let mut out = match v["goal"].as_str() {
        Some(goal) => {
            let n = tickets.iter().filter(|t| t["critical"] == true).count();
            format!("goal {goal} · * on its critical path ({n})\n")
        }
        None => "no goal: no critical path\n".into(),
    };
    if v["standing"] == true {
        out.insert_str(0, "standing: fleet-wide work, never delivered — never close it\n");
    }
    if v["delegation"] == true {
        out.insert_str(0, "delegated: its captain rules its confirmed escalations\n");
    }
    out += &format!("{:<12} {:<12} {:<8} {:<10} {:<8} {:<8} {}\n", "TICKET", "STATUS", "CLASS", "DISPATCH", "COG", "SHIP", "WAITING");
    for t in tickets {
        out += &format!(
            "{:<12} {:<12} {:<8} {:<10} {:<8} {:<8} {}\n",
            format!("{}{}", cell(t, "key"), if t["critical"] == true { "*" } else { "" }),
            cell(t, "status"),
            cell(t, "classification"),
            cell(t, "dispatched"),
            cell(t, "live_cog"),
            cell(t, "ship_state"),
            waiting(t),
        );
    }
    Ok(out)
}

/// The required `<KEY-N>` positional. Rejects a flag-looking arg (a mistyped flag silently
/// swallowed as a "ticket" is a no-op downstream — the bug this guards) and a non-ticket string,
/// so operator error fails loudly instead of no-op'ing.
fn require_ticket(args: &[String], verb: &str) -> Result<String> {
    let t = args.first().ok_or_else(|| anyhow!("{verb} needs <KEY-N>"))?;
    if t.starts_with('-') {
        bail!("{verb}: unexpected flag {t:?} — expected a ticket <KEY-N>");
    }
    ticket_key(t, verb)
}

/// A fleetd-injected cog env var (`FLEET_TICKET`, `FLEET_CONVOY`, `FLEET_SHIP`): what a cog's verbs
/// fill an omitted key with, so its commands carry no shell variable (Claude Code's allow rules
/// match only a command it can check before it runs; one with `"$FLEET_TICKET"` goes to auto mode's
/// classifier, which may block it).
fn own(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

/// Run by a cog fleetd spawned: each carries what it serves — a worker, sailor or hand its
/// ticket, a captain its convoy, the lookout its ship. The operator's sessions (the admiral, the
/// shipwright) carry none. A guard against slips, not a wall: a cog could unset it.
fn in_cog() -> bool {
    ["FLEET_TICKET", "FLEET_CONVOY", "FLEET_SHIP"].iter().any(|v| own(v).is_some())
}

fn below_captain() -> bool {
    in_cog() && captain_convoy().is_none()
}

/// A ticket verb's `<KEY-N>`: the first arg, else the cog's own ticket.
fn ticket_or_own(args: &[String], verb: &str) -> Result<String> {
    match (args.is_empty(), own("FLEET_TICKET")) {
        (true, Some(t)) => ticket_key(&t, verb),
        _ => require_ticket(args, verb),
    }
}

/// An MR verb's iid: `--iid` when given, else the cog's own MR — the lookout's `FLEET_SHIP`, or the
/// open MR of its `FLEET_TICKET`.
fn iid_or_own(iid: Option<i64>, verb: &str) -> Result<i64> {
    if let Some(iid) = iid {
        return Ok(iid);
    }
    if let Some(s) = own("FLEET_SHIP") {
        return s.parse().map_err(|_| anyhow!("{verb}: FLEET_SHIP isn't an iid: {s:?}"));
    }
    let ticket = own("FLEET_TICKET").ok_or_else(|| anyhow!("{verb} needs --iid <N>"))?;
    let (code, body) = wire::get_json(&socket(), &format!("/packet?ticket={ticket}"))?;
    anyhow::ensure!(code == 200, "fleetd ({code}): {body}");
    serde_json::from_str::<serde_json::Value>(&body)?
        .pointer("/ship/iid")
        .and_then(|i| i.as_i64())
        .ok_or_else(|| anyhow!("{verb}: {ticket} has no open MR"))
}

/// Validate a ticket key at the edge — the domain's `<PREFIX>-<n>` parse, tagged with the verb.
fn ticket_key(t: &str, verb: &str) -> Result<String> {
    domain::TicketKey::parse(t).map(|k| k.0).map_err(|e| anyhow!("{verb}: {e}"))
}

/// Validate a convoy key at the edge — same shape as a ticket key.
/// A convoy argument: its epic's key, its number (`2` or `#2`, looked up in the ledger), or `tender`.
fn convoy_key(c: &str, verb: &str) -> Result<String> {
    use domain::ports::ConvoyRepo;
    if c == "tender" {
        return tender().map_err(|e| anyhow!("{verb}: {e}"));
    }
    let Some(no) = convoy_no(c) else {
        return domain::ConvoyKey::parse(c).map(|k| k.0).map_err(|e| anyhow!("{verb}: {e}"));
    };
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    let key = ledger.convoy_by_no(no)?.ok_or_else(|| anyhow!("{verb}: no convoy #{no} (fleetc convoy list)"))?;
    Ok(key.0)
}

/// The project's tender, the standing convoy fleet.toml names (`tender = "<epic key>"`).
fn tender() -> Result<String> {
    let key = project_dir().tender()?;
    domain::ConvoyKey::parse(&key).map(|k| k.0).map_err(|e| anyhow!("tender: {e}"))
}

/// A convoy's number, as typed: `2` or `#2`. A ticket key never parses as one.
fn convoy_no(c: &str) -> Option<i64> {
    let n = c.strip_prefix('#').unwrap_or(c);
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse().ok()).flatten()
}

/// Parse + validate the uniform cog target for a control verb (§A): `--cog <kind>` is required, and
/// the key is per-cog — worker/sailor/hand need `--ticket`, a captain `--convoy`, the lookout neither.
/// A missing `--cog`, an unknown kind, or the wrong key errors here (fail-fast; fleetd re-validates).
fn require_cog_target(args: &[String], verb: &str) -> Result<wire::CogTarget> {
    let (mut cog, mut ticket, mut convoy, mut iid) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--cog" => cog = Some(take()?),
            "--ticket" => ticket = Some(take()?),
            "--convoy" => convoy = Some(convoy_key(&take()?, verb)?),
            "--iid" => iid = Some(take()?.parse().map_err(|_| anyhow!("{verb}: --iid takes an MR number"))?),
            other => bail!("{verb}: unknown flag {other:?}"),
        }
    }
    let cog = cog.ok_or_else(|| anyhow!("{verb} needs --cog <worker|sailor|hand|admiral|captain|lookout>"))?;
    let target = wire::CogTarget { cog, ticket, convoy, iid };
    validate_cog_target(&target, verb)?;
    Ok(target)
}

/// Validate a cog target's shape (shared by the control verbs + `send`): worker/sailor/hand need a
/// `--ticket`, a captain a `--convoy`, the lookout neither. An unknown kind or the wrong key errors.
fn validate_cog_target(t: &wire::CogTarget, verb: &str) -> Result<()> {
    let (cog, ticket, convoy) = (t.cog.as_str(), t.ticket.as_deref(), t.convoy.as_deref());
    if t.iid.is_some() && cog != "lookout" {
        bail!("{verb} --cog {cog}: --iid targets a lookout");
    }
    match cog {
        "worker" | "sailor" | "hand" | "boatswain" => {
            let t = ticket.ok_or_else(|| anyhow!("{verb} --cog {cog} needs --ticket <KEY-N>"))?;
            ticket_key(t, verb)?;
            if convoy.is_some() {
                bail!("{verb} --cog {cog}: --convoy is not valid — use --ticket");
            }
        }
        "captain" | "navigator" => {
            let c = convoy.ok_or_else(|| anyhow!("{verb} --cog {cog} needs --convoy <KEY>"))?;
            convoy_key(c, verb)?;
            if ticket.is_some() {
                bail!("{verb} --cog {cog}: --ticket is not valid — use --convoy");
            }
        }
        "lookout" => {
            if ticket.is_some() || convoy.is_some() {
                bail!("{verb} --cog lookout: use --iid <N> (its MR), or nothing for every lookout");
            }
        }
        other => bail!("{verb}: unknown --cog {other:?}"),
    }
    Ok(())
}

/// `fleetc send --cog <kind> [--ticket|--convoy|--iid] "<message>"` — push an operator message into the
/// target cog's tmux pane (typed + submitted as a prompt). The target is the same per-cog addressing
/// as the control verbs; the message is the lone positional. No broadcast — serialize sends if needed.
fn send(args: &[String]) -> Result<()> {
    submit("/send", &parse_send(args)?)
}

/// Parse `send`'s args into the wire DTO — the cog target (flags) + the message (lone positional),
/// validated. Split out from `send` so the parse is unit-testable without the socket.
fn parse_send(args: &[String]) -> Result<wire::SendMsg> {
    let (mut flags, mut message) = (Vec::new(), None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.starts_with("--") {
            flags.push(a.clone());
            flags.extend(it.next().cloned()); // its value; a missing one is require_cog_target's error
        } else if message.replace(a.clone()).is_some() {
            bail!("send: unexpected extra arg {a:?} — quote the message");
        }
    }
    let target = require_cog_target(&flags, "send")?;
    let message = message.ok_or_else(|| anyhow!("send needs a <message> (quote it)"))?;
    Ok(wire::SendMsg { target, message })
}

/// POST a validated DTO to fleetd and turn a non-200 into a clear error.
fn submit<T: serde::Serialize>(path: &str, body: &T) -> Result<()> {
    let socket = socket();
    let (code, resp) = wire::post_json(&socket, path, body)?;
    if code == 200 {
        Ok(())
    } else {
        bail!("fleetd rejected the request ({code}): {resp}")
    }
}

/// `fleetc plan` — show fleetd's latest reconcile plan: what it *would* do (dry-run: `planned[]`)
/// or *did* (live: `applied[]`/`failed[]`) last tick. The parity lens — read-only, so it works
/// while fleetd writes. Reads the project's `.fleet/ledger.db`.
fn plan(args: &[String]) -> Result<()> {
    use domain::ports::EventLog;
    if let Some(flag) = args.first() {
        bail!("unknown flag: {flag}");
    }
    let db = project_dir().ledger();
    let ledger = match ledger::SqliteLedger::open_readonly(&db) {
        Ok(l) => l,
        Err(_) => {
            println!("no ledger yet ({db})");
            return Ok(());
        }
    };
    match ledger.latest_tick()? {
        Some(tick) => print!("{}", render_plan(&tick)),
        None => println!("no tick has run yet"),
    }
    Ok(())
}

/// Render a `TickRan` event as a terse action list (generic over the payload JSON).
fn render_plan(tick: &domain::Event) -> String {
    let p = &tick.payload;
    let dry = p.get("dry_run").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let mut out = format!("plan @ {}  ({})\n", tick.created_at, if dry { "dry-run" } else { "live" });
    let fmt = |a: &serde_json::Value| -> String {
        let action = a.get("action").and_then(serde_json::Value::as_str).unwrap_or("?");
        let who = a.get("ticket").or_else(|| a.get("convoy")).and_then(serde_json::Value::as_str).unwrap_or("-");
        let kind = a.get("kind").and_then(serde_json::Value::as_str).unwrap_or("");
        format!("{action:<16} {who:<12} {kind}").trim_end().to_string()
    };
    if let Some(planned) = p.get("planned").and_then(serde_json::Value::as_array) {
        if planned.is_empty() {
            out += "  (nothing to do)\n";
        }
        for a in planned {
            out += &format!("  {}\n", fmt(a));
        }
        return out;
    }
    if let Some(applied) = p.get("applied").and_then(serde_json::Value::as_array) {
        for a in applied {
            out += &format!("  ✓ {}\n", fmt(a));
        }
    }
    if let Some(failed) = p.get("failed").and_then(serde_json::Value::as_array) {
        for f in failed {
            let err = f.get("error").and_then(serde_json::Value::as_str).unwrap_or("");
            if let Some(a) = f.get("action") {
                out += &format!("  ✗ {} — {err}\n", fmt(a));
            }
        }
    }
    out
}

/// `fleetc transcript` — resolve a cog's claude transcript jsonl and print its path (`--open`
/// opens it in `$EDITOR`). Reads the ledger read-only (like `plan`), finds the cog's live session,
/// and maps it to the transcript: the minted `harness_session_id` → the canonical project dir
/// (`~/.claude/projects/<cwd-encoded>/<id>.jsonl`, authoritative), or — for a pre-capture session
/// with no stored id — the newest jsonl in that dir (convention fallback).
fn transcript(args: &[String]) -> Result<()> {
    use domain::ports::{SessionRepo, ShipRepo};
    let open = args.iter().any(|a| a == "--open");
    let rest: Vec<String> = args.iter().filter(|a| a.as_str() != "--open").cloned().collect();
    let target = require_cog_target(&rest, "transcript")?;

    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;

    let kind = CrewKind::parse(&target.cog).ok_or_else(|| anyhow!("unknown --cog {:?}", target.cog))?;
    let ship = match target.iid {
        Some(iid) => Some(ledger.get_by_iid(iid)?.ok_or_else(|| anyhow!("no MR !{iid}"))?.id),
        None => None,
    };
    let session = SessionRepo::live(&ledger)?
        .into_iter()
        .find(|s| s.kind == kind && matches_target(s, &target, ship.as_ref()))
        .ok_or_else(|| anyhow!("no live {} session for that target", target.cog))?;

    let path = transcript_path(&session)?;
    if open {
        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "nvim".into());
        std::process::Command::new(editor).arg(&path).status()?;
    } else {
        println!("{}", path.display());
    }
    Ok(())
}

/// Does this live session match the cog target's key? Ticket for worker/sailor/hand/boatswain, convoy
/// for a captain, its MR (`ship`, resolved from `--iid`) for a lookout — any lookout when none is
/// named (kind already matched by the caller).
fn matches_target(s: &domain::Session, t: &wire::CogTarget, ship: Option<&domain::ShipId>) -> bool {
    match s.kind {
        CrewKind::Worker | CrewKind::Sailor | CrewKind::Hand | CrewKind::Admiral | CrewKind::Boatswain => {
            s.ticket.as_ref().map(|k| &k.0) == t.ticket.as_ref()
        }
        CrewKind::Captain | CrewKind::Navigator => s.convoy.as_ref().map(|k| &k.0) == t.convoy.as_ref(),
        CrewKind::Lookout => ship.is_none_or(|id| s.ship.as_ref() == Some(id)),
    }
}

/// Map a live session to its transcript jsonl: the stored harness id's file, or — no stored id —
/// the newest jsonl in the session's transcript folder.
fn transcript_path(s: &domain::Session) -> Result<std::path::PathBuf> {
    if let Some(path) = s.transcript() {
        return Ok(path);
    }
    let project_dir = s.transcript_dir().ok_or_else(|| anyhow!("HOME unset"))?;
    newest_jsonl(&project_dir)
        .ok_or_else(|| anyhow!("no transcript under {} (cog not started yet?)", project_dir.display()))
}

/// The newest `*.jsonl` in `dir` by mtime — the convention fallback when a session has no stored id.
fn newest_jsonl(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut jsonls: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    jsonls.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    jsonls.pop()
}

/// `fleetc review --iid <N>` — the MR's fresh review surface from the factory's forge:
/// `{open_threads, floating_notes}`. One call replacing the bash mr-open-threads + mr-floating-notes.
/// Routes through fleetd (fresh — a cog resolving review needs current state).
fn review(args: &[String]) -> Result<()> {
    let iid = require_iid(args, "review")?;
    let socket = socket();
    let (code, body) = wire::get_json(&socket, &format!("/review?iid={iid}"))?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    println!("{body}");
    Ok(())
}

/// `fleetc rereview --iid <N> --user <username>` — ask a reviewer holding a change request to look
/// again (GitLab's ↻ beside them). Their request lifts only when they approve.
fn rereview(args: &[String]) -> Result<()> {
    let (mut iid, mut user) = (None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--iid" => iid = Some(take()?.parse::<i64>().map_err(|_| anyhow!("--iid must be a number"))?),
            "--user" => user = Some(take()?),
            other => bail!("unknown flag: {other}"),
        }
    }
    let user = user.ok_or_else(|| anyhow!("--user required"))?;
    post_and_print("/rereview", &wire::RereviewCmd { iid: iid_or_own(iid, "rereview")?, user })
}

/// `fleetc reply --iid <N> --thread <id> --body <text|-> [--resolve]` — answer one review thread
/// (`--body -` reads stdin), resolving it once its ask is addressed.
fn reply(args: &[String]) -> Result<()> {
    let (mut iid, mut thread, mut body, mut resolve, mut disposition, mut deferred_to) = (None, None, None, false, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--iid" => iid = Some(take()?.parse::<i64>().map_err(|_| anyhow!("--iid must be a number"))?),
            "--thread" => thread = Some(take()?),
            "--body" => body = Some(take()?),
            "--resolve" => resolve = true,
            "--disposition" => disposition = Some(take()?),
            "--deferred-to" => deferred_to = Some(ticket_key(&take()?, "reply --deferred-to")?),
            other => bail!("unknown flag: {other}"),
        }
    }
    if let Some(d) = &disposition {
        let names = domain::Disposition::ALL.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(" | ");
        let d = domain::Disposition::parse(d).ok_or_else(|| anyhow!("--disposition {d:?}: one of {names}"))?;
        anyhow::ensure!((d == domain::Disposition::Deferred) == deferred_to.is_some(), "--deferred-to <KEY> goes with --disposition deferred, and only with it");
    }
    let cog = outcome_cog();
    if cog.as_deref().is_some_and(|c| c.starts_with("sailor:")) && resolve && disposition.is_none() {
        bail!("a sailor's resolving reply says how it settled the thread: --disposition fixed | already_satisfied | refuted | declined | blocked | deferred");
    }
    let body = body_text(body.ok_or_else(|| anyhow!("--body required"))?)?;
    post_and_print("/reply", &wire::ReplyCmd {
        iid: iid_or_own(iid, "reply")?,
        thread: thread.ok_or_else(|| anyhow!("--thread required"))?,
        body,
        resolve,
        disposition,
        deferred_to,
        cog,
    })
}

/// The review-loop cog posting, as fleetd records its outcomes: `lookout:<iid>` (`FLEET_SHIP`) or
/// `sailor:<ticket>` (`FLEET_TICKET`, a sailor's — a worker's own replies aren't dispositions).
fn outcome_cog() -> Option<String> {
    if let Some(iid) = own("FLEET_SHIP") {
        return Some(format!("lookout:{iid}"));
    }
    let ticket = own("FLEET_TICKET")?;
    (own("FLEET_COG").as_deref() == Some("sailor")).then(|| format!("sailor:{ticket}"))
}

fn findings_counts(spec: &str) -> Result<Vec<(String, u32)>> {
    spec.split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let (sev, n) = p.split_once('=').ok_or_else(|| anyhow!("--findings {p:?}: severity=count"))?;
            let sev = domain::Severity::parse(sev.trim()).ok_or_else(|| anyhow!("--findings {sev:?}: must_fix | should_fix | nit | held"))?;
            Ok((sev.as_str().to_string(), n.trim().parse().map_err(|_| anyhow!("--findings {p:?}: a count"))?))
        })
        .collect()
}

/// `fleetc export <file>` — snapshot the project's ledger (its state: tickets, ships, orders,
/// sessions, events) into `<file>`: a consistent, standalone copy (`VACUUM INTO`), taken read-only
/// beside a running fleetd. Name it as you like, e.g. with `$(date -u +%Y%m%dT%H%M%SZ)`.
/// Telemetry (the spend log) isn't state and isn't exported.
/// `fleetc ledger [<sql> | --full]` — read the project's ledger through `sqlite3 -readonly -box`:
/// the query printed as a table; `--full`, every table (the event log: its newest rows); with
/// neither, an interactive shell (`.tables`, `.schema <t>`). Read-only: fleetd stays the single
/// writer. Exits with sqlite3's own status.
fn read_ledger(args: &[String]) -> Result<()> {
    let ledger = project_dir().ledger();
    anyhow::ensure!(std::path::Path::new(&ledger).exists(), "no ledger yet: {ledger} doesn't exist (start fleetd once)");
    let sqlite = || {
        let mut c = std::process::Command::new("sqlite3");
        c.args(["-readonly", "-box", &ledger]);
        c
    };
    let spawned = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => anyhow!("sqlite3 isn't on PATH (needs 3.33+ for -box)"),
        _ => anyhow!("sqlite3: {e}"),
    };
    let status = match args {
        [flag] if flag == "--full" => {
            let names = sqlite().arg("-list").arg(TABLES).output().map_err(spawned)?;
            anyhow::ensure!(names.status.success(), "sqlite3: {}", String::from_utf8_lossy(&names.stderr).trim());
            let script = full_dump(&String::from_utf8_lossy(&names.stdout));
            let mut child = sqlite().stdin(std::process::Stdio::piped()).spawn().map_err(spawned)?;
            use std::io::Write as _;
            child.stdin.take().expect("piped stdin").write_all(script.as_bytes())?;
            child.wait()?
        }
        [] => sqlite().status().map_err(spawned)?,
        _ => sqlite().arg(args.join(" ")).status().map_err(spawned)?,
    };
    std::process::exit(status.code().unwrap_or(1));
}

/// The ledger's tables, by name (sqlite's own bookkeeping left out).
const TABLES: &str = "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name";
/// How much of the event log `--full` shows — it's thousands of rows; the rest is one query away.
const EVENTS_SHOWN: usize = 50;

/// The sqlite3 script `ledger --full` runs: each table under a `── name · N rows` heading, long
/// cells wrapped; the event log newest first, cut to `EVENTS_SHOWN`.
fn full_dump(tables: &str) -> String {
    let mut script = String::new();
    for t in tables.lines().map(str::trim).filter(|t| !t.is_empty()) {
        let (rows, note) = if t == "events" {
            (format!("SELECT * FROM events ORDER BY seq DESC LIMIT {EVENTS_SHOWN};"), format!(" (newest {EVENTS_SHOWN})"))
        } else {
            (format!("SELECT * FROM \"{t}\";"), String::new())
        };
        script.push_str(&format!(
            ".mode list\nSELECT char(10) || '── {t} · ' || count(*) || ' rows{note}' FROM \"{t}\";\n.mode box --wrap 60\n{rows}\n"
        ));
    }
    script
}

fn export(args: &[String]) -> Result<()> {
    let [file] = args else { bail!("usage: fleetc export <file>") };
    let ledger = project_dir().ledger();
    anyhow::ensure!(std::path::Path::new(&ledger).exists(), "no state to export: {ledger} doesn't exist yet");
    anyhow::ensure!(!std::path::Path::new(file).exists(), "{file} already exists — export to a new file");
    if let Some(dir) = std::path::Path::new(file).parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    ledger::snapshot(&ledger, file)?;
    println!("exported the ledger → {file}");
    Ok(())
}

/// `fleetc import <file>` — restore a ledger snapshot into the project's `.fleet/`. Refused while
/// fleetd is running for this project, or when the file's schema is newer than this build's (an
/// older one is fine: fleetd migrates it on open).
fn import(args: &[String]) -> Result<()> {
    let [file] = args else { bail!("usage: fleetc import <file>") };
    import_into(project_dir(), std::path::Path::new(file))
}

fn import_into(project: &project::Project, file: &std::path::Path) -> Result<()> {
    // 1. fleetd must not be running: something answering on the project's socket means it is. A
    //    socket file nothing answers on is a crash leftover — remove it.
    let socket = project.socket();
    match std::os::unix::net::UnixStream::connect(&socket) {
        Ok(_) => bail!("fleetd is running for this project — stop it first (make stop), then import"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(&socket)?,
        Err(e) => bail!("can't tell whether fleetd is running ({socket}: {e})"),
    }
    // 2. Check the snapshot before touching anything.
    let found = ledger::schema_version(&file.to_string_lossy())
        .map_err(|e| anyhow!("{}: not a ledger snapshot ({e})", file.display()))?;
    anyhow::ensure!(
        (1..=ledger::SCHEMA_VERSION).contains(&found),
        "{} is ledger schema v{found}, this build reads up to v{} — use a matching build",
        file.display(),
        ledger::SCHEMA_VERSION
    );
    // 3. Restore. The live ledger's -wal/-shm go first: a stale write-ahead log would be replayed
    //    onto the restored database. The copy lands under a temp name, then renames into place.
    std::fs::create_dir_all(project.runtime())?;
    let dst = project.ledger();
    for side in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{dst}{side}"));
    }
    let tmp = format!("{dst}.importing");
    std::fs::copy(file, &tmp)?;
    std::fs::rename(&tmp, &dst)?;
    println!("imported {} → the ledger — start the fleet to resume from it", file.display());
    Ok(())
}

/// `fleetc ship --iid <N>` — one MR (ours or an ally's) as JSON: the ship, its snapshot, and the
/// ref to fetch its head by (`git fetch origin <fetch_ref>`).
fn ship(args: &[String]) -> Result<()> {
    let iid = require_iid(args, "ship")?;
    let (code, body) = wire::get_json(&socket(), &format!("/ship?iid={iid}"))?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    println!("{body}");
    Ok(())
}

/// `fleetc crossings [--iid <N>] [--brief]` — the MR (default: `FLEET_SHIP`) beside our open tickets,
/// as JSON: what each one's MR shares with it, and each ticket's text unless `--brief`.
fn crossings(args: &[String]) -> Result<()> {
    let brief = args.iter().any(|a| a == "--brief");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--brief").cloned().collect();
    let iid = require_iid(&rest, "crossings")?;
    let (code, body) = wire::get_json(&socket(), &format!("/crossings?iid={iid}{}", if brief { "&brief=1" } else { "" }))?;
    anyhow::ensure!(code == 200, "fleetd ({code}): {body}");
    println!("{body}");
    Ok(())
}

/// `fleetc diff --iid <N> --path <file>` — one MR's diff of one file, as the forge shows it.
fn diff(args: &[String]) -> Result<()> {
    let (mut iid, mut path) = (None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--iid" => iid = Some(take()?.parse::<i64>().map_err(|_| anyhow!("--iid must be a number"))?),
            "--path" => path = Some(take()?),
            other => bail!("diff: unknown flag {other:?}"),
        }
    }
    let (iid, path) = (iid.ok_or_else(|| anyhow!("diff needs --iid <N>"))?, path.ok_or_else(|| anyhow!("diff needs --path <file>"))?);
    let (code, body) = wire::get_json(&socket(), &format!("/diff?iid={iid}&path={}", wire::pct_encode(&path)))?;
    anyhow::ensure!(code == 200, "fleetd ({code}): {body}");
    print!("{body}");
    Ok(())
}

/// `fleetc review-post --iid <N> --body <text|-> [--approve | --unapprove | --thread | --request-changes]`
/// — post one review comment on an MR (`--body -` reads stdin), then approve it, withdraw the
/// approval, or request changes on it, when asked; or open it as one resolvable thread.
fn review_post(args: &[String]) -> Result<()> {
    let (mut iid, mut body, mut approve, mut unapprove, mut thread, mut request_changes) = (None, None, false, false, false, false);
    let (mut severity, mut findings) = (None, Vec::new());
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--iid" => iid = Some(take()?.parse::<i64>().map_err(|_| anyhow!("--iid must be a number"))?),
            "--body" => body = Some(take()?),
            "--approve" => approve = true,
            "--unapprove" => unapprove = true,
            "--thread" => thread = true,
            "--request-changes" => request_changes = true,
            "--severity" => {
                let v = take()?;
                severity = Some(domain::Severity::parse(&v).ok_or_else(|| anyhow!("--severity {v:?}: must_fix | should_fix | nit | held"))?.as_str().to_string());
            }
            "--findings" => findings = findings_counts(&take()?)?,
            other => bail!("unknown flag: {other}"),
        }
    }
    anyhow::ensure!(severity.is_none() || thread, "--severity goes on one finding's --thread");
    let cog = outcome_cog();
    anyhow::ensure!(
        [approve, unapprove, thread, request_changes].iter().filter(|&&f| f).count() <= 1,
        "--approve, --unapprove, --thread and --request-changes don't mix: one verdict per post"
    );
    let body = body_text(body.ok_or_else(|| anyhow!("--body required"))?)?;
    let cmd = wire::ReviewPostCmd { iid: iid_or_own(iid, "review-post")?, body, approve, thread, request_changes, unapprove, severity, findings, cog };
    post_and_print("/review-post", &cmd)
}

/// `fleetc ci --iid <N>` — the MR's CI as JSON: `{status, failed: [{name, url, log_excerpt}]}`, failed
/// child pipelines included — what fleet-repair classifies.
fn ci(args: &[String]) -> Result<()> {
    let (mut job, mut iid) = (None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--job" => job = Some(take()?),
            "--iid" => iid = Some(take()?.parse::<i64>().map_err(|_| anyhow!("ci: --iid must be an integer"))?),
            other => bail!("ci: unknown flag {other:?}"),
        }
    }
    let iid = iid_or_own(iid, "ci")?;
    let path = match &job {
        Some(job) => format!("/ci-job?iid={iid}&job={}", wire::pct_encode(job)),
        None => format!("/ci?iid={iid}"),
    };
    let (code, body) = wire::get_json(&socket(), &path)?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    println!("{body}");
    Ok(())
}

/// `fleetc retry-ci --iid <N>` — re-run the MR's failed CI jobs (a transient failure's fix).
fn retry_ci(args: &[String]) -> Result<()> {
    let iid = require_iid(args, "retry-ci")?;
    post_and_print(&format!("/retry-ci?iid={iid}"), &serde_json::json!({}))
}

/// `fleetc rebase --iid <N>` — server-side rebase the MR via the factory's forge (`GlabForge::rebase`).
fn rebase(args: &[String]) -> Result<()> {
    let iid = require_iid(args, "rebase")?;
    post_and_print(&format!("/rebase?iid={iid}"), &serde_json::json!({}))
}

/// `fleetc launch --title <t> --body <text> [--ticket <KEY-N>] [--target <branch>] [--draft]
/// [--worktree <path>]` — launch a ship: open the MR for the branch checked out in the worktree
/// (default: the current dir), assigned to you. The target defaults to the ticket's fork base,
/// else origin's default branch. The branch must already be pushed. Prints the MR's URL.
fn launch(args: &[String]) -> Result<()> {
    let (mut ticket, mut target, mut title, mut description, mut worktree) = (None, None, None, None, None);
    let mut draft = false;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--ticket" => ticket = Some(ticket_key(&take()?, "launch")?),
            "--target" => target = Some(take()?),
            "--title" => title = Some(take()?),
            "--body" => description = Some(take()?),
            "--worktree" => worktree = Some(take()?),
            "--draft" => draft = true,
            other => bail!("unknown flag: {other}"),
        }
    }
    let ticket = match ticket {
        Some(t) => Some(t),
        None => own("FLEET_TICKET").map(|t| ticket_key(&t, "launch")).transpose()?,
    };
    let worktree = match worktree {
        Some(w) => w,
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    post_and_print("/launch", &wire::LaunchCmd {
        ticket,
        worktree,
        target,
        title: title.ok_or_else(|| anyhow!("--title required"))?,
        description: description.ok_or_else(|| anyhow!("--body required"))?,
        draft,
    })
}

/// `fleetc arm <KEY-N>` — arm the ticket's open MR to merge once its gates pass (the sailor's land
/// step). fleetd refuses while the ticket is held or has an open blocker, and says which.
fn arm(args: &[String]) -> Result<()> {
    let ticket = ticket_or_own(args, "arm")?;
    post_and_print("/arm", &wire::ArmCmd { ticket })
}

/// `fleetc moor <KEY-N>` — keep the ticket's MR sailing (its sailor rebases, answers reviews, fixes
/// CI) but never armed: fleetd disarms it and `arm` refuses. `fleetc unmoor` casts it off.
fn moor(args: &[String], moored: bool) -> Result<()> {
    let verb = if moored { "moor" } else { "unmoor" };
    let [key] = args else { bail!("usage: fleetc {verb} <KEY-N>") };
    post_and_print("/moor", &wire::MoorCmd { ticket: ticket_key(key, verb)?, moored })
}

/// `fleetc ticket <KEY-N> | new … | block|unblock … | relate|unrelate … | epic … | edit … | comment …` — read or write tickets through
/// the project's tracker (Jira, the filesystem, …): one verb, whichever adapter fleet.toml picks.
fn ticket(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("new") => ticket_new(&args[1..]),
        Some(sub @ ("block" | "unblock" | "relate" | "unrelate" | "duplicate" | "unduplicate" | "link" | "unlink")) => ticket_link(sub, &args[1..]),
        Some("search") => ticket_search(&args[1..]),
        Some("epic") => ticket_epic(&args[1..]),
        Some(sub @ ("sprint" | "backlog")) => ticket_sprint(sub, &args[1..]),
        Some(sub @ ("edit" | "comment")) => ticket_text(sub, &args[1..]),
        Some(key) if !key.starts_with('-') => match args.get(1).map(String::as_str) {
            Some("--where") => ticket_where(&ticket_key(key, "ticket")?),
            _ => ticket_show(&ticket_key(key, "ticket")?),
        },
        None | Some("--where") if own("FLEET_TICKET").is_some() => {
            let key = ticket_or_own(&[], "ticket")?;
            if args.is_empty() { ticket_show(&key) } else { ticket_where(&key) }
        }
        _ => bail!("usage: fleetc ticket [<KEY-N>] | new --title <t> --type <type> … | search <query> [--full] | block|unblock <KEY-N> --by <KEY-N> | relate|unrelate <KEY-N> --to <KEY-N> | duplicate|unduplicate <KEY-N> --of <KEY-N> | epic <KEY-N> <EPIC> | sprint|backlog <KEY-N> | edit [<KEY-N>] [--body <text|->] [--title|--component|--label|--points …] | comment [<KEY-N>] --body <text|->"),
    }
}

/// `fleetc ticket <KEY> --where` — print where a person opens the ticket: a URL (Jira) or a file
/// path (the filesystem tracker), for `open "$(fleetc ticket KEY --where)"`.
fn ticket_where(key: &str) -> Result<()> {
    let (code, body) = wire::get_json(&socket(), &format!("/ticket?ticket={key}"))?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    let d: serde_json::Value = serde_json::from_str(&body)?;
    let location = d["location"].as_str().unwrap_or("");
    if location.is_empty() {
        bail!("{key}: the tracker reports no location for it");
    }
    println!("{location}");
    Ok(())
}

/// `fleetc ticket search <query> [--full]` — the tickets the query matches (Jira: JQL, paged to the
/// end), one line each: key, status, type, title. `--full` prints each one as `fleetc ticket` does.
fn ticket_search(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: fleetc ticket search <query> | --terms <term>… [--convoy <KEY>] [--full]   (Jira: the query is JQL)";
    let (mut full, mut convoy, mut terms, mut words) = (false, None, Vec::new(), Vec::new());
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--full" => full = true,
            "--convoy" => convoy = Some(convoy_key(it.next().ok_or_else(|| anyhow!("{USAGE}"))?, "ticket search")?),
            "--terms" => {
                while let Some(t) = it.next_if(|t| !t.starts_with("--")) {
                    terms.push(t.clone());
                }
            }
            _ => words.push(a.clone()),
        }
    }
    let query = words.join(" ");
    if query.trim().is_empty() == terms.is_empty() {
        bail!("{USAGE}");
    }
    let (code, body) = wire::post_json(&socket(), "/ticket-search", &wire::TicketSearchCmd { query, terms, convoy })?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    let found: Vec<serde_json::Value> = serde_json::from_str(&body)?;
    for d in &found {
        if full {
            println!("{}", render_ticket(d));
        } else {
            let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
            let t = &d["ticket"];
            println!("{}\t{}\t{}\t{}", s(&t["key"]), s(&t["status"]), s(&d["kind"]), s(&t["title"]));
        }
    }
    eprintln!("{} found", found.len());
    Ok(())
}

/// Print a ticket's full text: a facts line, the title, its links, then the description.
fn ticket_show(key: &str) -> Result<()> {
    let (code, body) = wire::get_json(&socket(), &format!("/ticket?ticket={key}"))?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    let d: serde_json::Value = serde_json::from_str(&body)?;
    print!("{}", render_ticket(&d));
    Ok(())
}

fn render_ticket(d: &serde_json::Value) -> String {
    let t = &d["ticket"];
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let mut facts = vec![s(&t["key"]), s(&d["kind"]), s(&t["status"])];
    if let Some(a) = t["assignee"].as_str() {
        facts.push(format!("assignee {a}"));
    }
    if let Some(p) = d["priority"].as_str() {
        facts.push(format!("priority {p}"));
    }
    if let Some(p) = d["points"].as_u64() {
        facts.push(format!("{p} point{}", if p == 1 { "" } else { "s" }));
    }
    let mut links = Vec::new();
    if let Some(c) = t["convoy"].as_str() {
        links.push(format!("convoy {c}"));
    }
    let keys = |v: &serde_json::Value| v.as_array().into_iter().flatten().map(s).collect::<Vec<_>>().join(", ");
    for (what, keys) in [
        ("blocked by", keys(&t["blocked_by"])),
        ("relates to", keys(&d["related"])),
        ("duplicates", keys(&d["duplicates"])),
        ("components", keys(&d["components"])),
        ("labels", keys(&t["labels"])),
        ("fix version", keys(&d["fix_versions"])),
        ("sprint", keys(&d["sprints"])),
    ] {
        if !keys.is_empty() {
            links.push(format!("{what} {keys}"));
        }
    }
    for l in d["links"].as_array().into_iter().flatten() {
        links.push(format!("{} {}", s(&l["verb"]), s(&l["other"])));
    }
    let mut out = format!("{}\n{}\n", facts.join(" · "), s(&t["title"]));
    if !links.is_empty() {
        out.push_str(&format!("{}\n", links.join(" · ")));
    }
    if let Some(reason) = d["held"].as_str() {
        out.push_str(&format!("held by the fleet{}\n", if reason.is_empty() { String::new() } else { format!(": {reason}") }));
    }
    let description = s(&d["description"]);
    if !description.trim().is_empty() {
        out.push_str(&format!("\n{}\n", description.trim_end()));
    }
    out
}

/// `fleetc ticket new --title <t> --type <type> [--convoy <KEY>] [--blocked-by <KEY-N>]… [--body <text>|-]`
/// — create a ticket in To Do; `--body -` reads the description from stdin. Prints the new key.
fn ticket_new(args: &[String]) -> Result<()> {
    if in_cog() && lane_convoy().is_none() {
        bail!("a cog doesn't file tickets — propose it for the operator: fleetc propose … (/fleet-propose)");
    }
    post_and_print("/ticket-new", &wire::TicketNewCmd { captain: lane_convoy(), ..draft_flags(args, "ticket new")? })
}

/// The ticket-draft flags `ticket new` and `propose` share: `--title`, `--type`, `--convoy`,
/// `--blocked-by`…, `--label`…, `--component`…, `--points <N>`, `--priority <p>`, `--fix-version <v>`…,
/// `--body <text>|-` (`-` reads stdin).
fn draft_flags(args: &[String], verb: &str) -> Result<wire::TicketNewCmd> {
    let (mut title, mut kind, mut convoy, mut body, mut points, mut priority) = (None, None, None, String::new(), None, None);
    let (mut blocked_by, mut labels, mut components, mut fix_versions) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--title" => title = Some(take()?),
            "--type" => kind = Some(take()?),
            "--convoy" => convoy = Some(convoy_key(&take()?, verb)?),
            "--blocked-by" => blocked_by.push(ticket_key(&take()?, verb)?),
            "--label" => labels.push(take()?),
            "--component" => components.push(take()?),
            "--points" => points = Some(points_value(&take()?)?),
            "--priority" => priority = Some(take()?),
            "--fix-version" => fix_versions.push(take()?),
            "--body" => body = take()?,
            other => bail!("unknown flag: {other}"),
        }
    }
    Ok(wire::TicketNewCmd {
        labels,
        components,
        points,
        priority,
        fix_versions,
        title: title.ok_or_else(|| anyhow!("--title required"))?,
        kind: kind.ok_or_else(|| anyhow!("--type required (story, bug, task, epic, …)"))?,
        description: body_text(body)?,
        convoy,
        blocked_by,
        captain: None,
    })
}

/// `fleetc propose …` — a cog holds work it found for the operator instead of filing it: a new
/// ticket (the `ticket new` flags), or `--existing <KEY> --why <text>` to take on one that exists.
/// The proposing ticket is the cog's own (`FLEET_TICKET`, which fleetd injects at spawn); either
/// shape lands in its convoy on accept unless `--convoy` names another.
fn propose(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a == "--amend") {
        return propose_amendment(args);
    }
    let proposed = if args.iter().any(|a| a == "--existing") {
        let (mut ticket, mut why, mut convoy) = (None, None, None);
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
            match flag.as_str() {
                "--existing" => ticket = Some(ticket_key(&take()?, "propose")?),
                "--why" => why = Some(take()?),
                "--convoy" => convoy = Some(convoy_key(&take()?, "propose")?),
                other => bail!("propose --existing takes --why and --convoy, not {other}"),
            }
        }
        let why = why.ok_or_else(|| anyhow!("propose --existing needs --why <text>: why take it on"))?;
        let ticket = ticket.ok_or_else(|| anyhow!("propose --existing needs a <KEY-N>"))?;
        wire::ProposedCmd::Existing { ticket, why, convoy }
    } else {
        wire::ProposedCmd::New(draft_flags(args, "propose")?)
    };
    let from_ticket = match std::env::var("FLEET_TICKET") {
        Ok(t) if !t.is_empty() => Some(ticket_key(&t, "propose (FLEET_TICKET)")?),
        _ => None,
    };
    let (code, resp) = wire::post_json(&socket(), "/propose", &wire::ProposeCmd { from_ticket, proposed })?;
    if code != 200 {
        bail!("fleetd ({code}): {resp}");
    }
    println!("{resp}");
    Ok(())
}

fn propose_amendment(args: &[String]) -> Result<()> {
    let usage = "usage: fleetc propose --amend <KEY-N> --threads <id>[,<id>…] --body <text|->";
    let (mut ticket, mut threads, mut body) = (None, vec![], None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--amend" => ticket = Some(ticket_key(&take()?, "propose --amend")?),
            "--threads" => threads.extend(take()?.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from)),
            "--body" => body = Some(body_text(take()?)?),
            _ => bail!("{usage}"),
        }
    }
    let from_ticket = own("FLEET_TICKET").ok_or_else(|| anyhow!("propose --amend comes from a sailor's ticket (FLEET_TICKET)"))?;
    let cmd = wire::AmendCmd {
        from_ticket: ticket_key(&from_ticket, "propose --amend (FLEET_TICKET)")?,
        ticket: ticket.ok_or_else(|| anyhow!("{usage}"))?,
        edit: body.ok_or_else(|| anyhow!("{usage}"))?,
        threads,
    };
    post_and_print("/amend", &cmd)
}

fn amendments(args: &[String]) -> Result<()> {
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    let scope = match args {
        [flag, key] if flag == "--ticket" => Scope::Ticket(ticket_key(key, "amendments")?),
        [flag, key] if flag == "--convoy" => Scope::Convoy(convoy_key(key, "amendments")?),
        [flag] if flag == "--all" => Scope::Open,
        [] => match (own("FLEET_TICKET"), lane_convoy()) {
            (Some(t), _) => Scope::Ticket(ticket_key(&t, "amendments (FLEET_TICKET)")?),
            (None, Some(c)) => Scope::Convoy(convoy_key(&c, "amendments (FLEET_CONVOY)")?),
            (None, None) => Scope::Open,
        },
        _ => bail!("usage: fleetc amendments [--ticket <KEY-N> | --convoy <KEY> | --all]"),
    };
    let from = |t: &domain::TicketKey| domain::ports::AmendmentRepo::amendments_from(&ledger, t);
    let listed: Vec<domain::Amendment> = match scope {
        Scope::Ticket(t) => from(&domain::TicketKey(t))?,
        Scope::Convoy(c) => {
            let mut open = vec![];
            for t in domain::ports::TicketRepo::board(&ledger)?.into_iter().filter(|t| t.convoy.as_ref().is_some_and(|k| k.0 == c)) {
                open.extend(from(&t.key)?.into_iter().filter(|a| a.ended_at.is_none()));
            }
            open
        }
        Scope::Open => domain::ports::AmendmentRepo::open_amendments(&ledger)?,
    };
    print!("{}", render_amendments(&listed));
    Ok(())
}

enum Scope {
    Ticket(String),
    Convoy(String),
    Open,
}

fn render_amendments(list: &[domain::Amendment]) -> String {
    if list.is_empty() {
        return "no amendments\n".into();
    }
    list.iter()
        .map(|a| {
            let state = match (a.outcome, &a.referred) {
                (Some(o), _) => format!("{} — {}", o.as_str(), a.reason.as_deref().unwrap_or("")),
                (None, Some(why)) => format!("referred to the operator — {why}"),
                (None, None) => "open".to_string(),
            };
            let threads = if a.threads.is_empty() { "—".to_string() } else { a.threads.join(", ") };
            format!("#{} {} ← {} · {} · threads {}\n  {}\n{}\n\n", a.id.0, a.ticket.0, a.from_ticket.0, a.created_at, threads, state, a.edit.trim_end())
        })
        .collect()
}

fn amendment(args: &[String]) -> Result<()> {
    let usage = "usage: fleetc amendment refuse|refer|applied <N> --why <text>";
    let [verb, id, flag, why] = args else { bail!("{usage}") };
    let (refer, applied) = match verb.as_str() {
        "refuse" => (false, false),
        "refer" => (true, false),
        "applied" => (false, true),
        _ => bail!("{usage}"),
    };
    if flag != "--why" {
        bail!("{usage}");
    }
    if below_captain() {
        bail!("a cog doesn't settle amendments — its convoy's captain does");
    }
    let id = id.trim_start_matches('#').parse::<i64>().map_err(|_| anyhow!("an amendment id is a number, got {id:?}"))?;
    post_and_print("/amendment", &wire::AmendmentCmd { id, refer, applied, why: why.clone(), captain: captain_convoy() })
}

/// `fleetc proposal` — the open proposals; `<id>`: one in full; `accept <id> [--convoy <KEY>]`:
/// accept it (a new ticket is filed — prints the ticket either way); `drop <id>`: discard it.
/// Reads are off the ledger. Settled by the operator, or a delegated convoy's captain for its own
/// cogs' proposals; never another cog.
fn proposal(args: &[String]) -> Result<()> {
    let settling = args.first().is_some_and(|a| a == "accept" || a == "drop");
    if settling && below_captain() && !is_navigator() {
        bail!("a cog doesn't settle proposals — the operator does");
    }
    let (args, why) = match args.iter().position(|a| a == "--why") {
        Some(i) => (args.iter().enumerate().filter(|(j, _)| *j != i && *j != i + 1).map(|(_, a)| a.clone()).collect::<Vec<_>>(), args.get(i + 1).cloned()),
        None => (args.to_vec(), None),
    };
    let args = args.as_slice();
    let navigator = is_navigator();
    if settling && navigator && why.as_deref().is_none_or(|w| w.trim().is_empty()) {
        bail!("a navigator's settle says why (--why): the path it serves, or the ticket that covers it");
    }
    let lane = if navigator { lane_convoy() } else { captain_convoy() };
    let id = |s: Option<&String>| -> Result<i64> {
        let s = s.ok_or_else(|| anyhow!("needs a proposal <id>"))?;
        s.parse().map_err(|_| anyhow!("a proposal id is a number, got {s:?}"))
    };
    match args.first().map(String::as_str) {
        None => print!("{}", render_proposals(&pending_proposals()?)),
        Some("--convoy") => {
            let c = args.get(1).ok_or_else(|| anyhow!("usage: fleetc proposal --convoy <KEY>"))?;
            let convoy = domain::ConvoyKey(convoy_key(c, "proposal --convoy")?);
            let ledger = ledger::SqliteLedger::open_readonly(&project_dir().ledger())?;
            let board = domain::ports::TicketRepo::board(&ledger)?;
            print!("{}", render_proposals(&bound_for(pending_proposals()?, &board, &convoy)));
        }
        Some("accept") => {
            let convoy = match args.get(2..).unwrap_or_default() {
                [] => None,
                [flag, c] if flag == "--convoy" => Some(convoy_key(c, "proposal accept")?),
                _ => bail!("usage: fleetc proposal accept <id> [--convoy <KEY>]"),
            };
            let convoy = if navigator { convoy.or_else(|| lane.clone()) } else { convoy };
            post_and_print("/proposal-accept", &wire::ProposalCmd { id: id(args.get(1))?, convoy, captain: lane.clone(), navigator, why: why.clone() })?;
        }
        Some("drop") => post_and_print("/proposal-drop", &wire::ProposalCmd { id: id(args.get(1))?, convoy: None, captain: lane.clone(), navigator, why: why.clone() })?,
        Some(_) => {
            let want = id(args.first())?;
            let p = pending_proposals()?.into_iter().find(|p| p.id.0 == want).ok_or_else(|| anyhow!("no open proposal {want}"))?;
            print!("{}", render_proposal(&p));
        }
    }
    Ok(())
}

fn pending_proposals() -> Result<Vec<domain::Proposal>> {
    let db = project_dir().ledger();
    let ledger = ledger::SqliteLedger::open_readonly(&db).map_err(|_| anyhow!("no ledger yet ({db})"))?;
    domain::ports::ProposalRepo::pending(&ledger)
}

fn bound_for(ps: Vec<domain::Proposal>, board: &[domain::Ticket], convoy: &domain::ConvoyKey) -> Vec<domain::Proposal> {
    let ours = |k: &domain::TicketKey| board.iter().any(|t| &t.key == k && t.convoy.as_ref() == Some(convoy));
    ps.into_iter().filter(|p| p.proposed.convoy() == Some(convoy) || p.from_ticket.as_ref().is_some_and(ours)).collect()
}

fn render_proposals(ps: &[domain::Proposal]) -> String {
    if ps.is_empty() {
        return "no open proposals\n".into();
    }
    let key = |k: Option<&String>| k.cloned().unwrap_or_else(|| "—".into());
    ps.iter()
        .map(|p| {
            let from = key(p.from_ticket.as_ref().map(|k| &k.0));
            let convoy = key(p.proposed.convoy().map(|c| &c.0));
            let (kind, what) = match &p.proposed {
                domain::Proposed::New(d) => (d.kind.as_str(), d.title.clone()),
                domain::Proposed::Existing { ticket, why, .. } => ("exists", format!("{} · {why}", ticket.0)),
            };
            format!("{:<4} {from:<12} {convoy:<12} {kind:<6} {what}\n", p.id.0)
        })
        .collect()
}

fn render_proposal(p: &domain::Proposal) -> String {
    let mut facts = vec![format!("proposal {}", p.id.0)];
    let body = match &p.proposed {
        domain::Proposed::New(d) => {
            facts.extend([d.kind.clone(), p.created_at.clone()]);
            p.from_ticket.iter().for_each(|t| facts.push(format!("from {}", t.0)));
            d.convoy.iter().for_each(|c| facts.push(format!("convoy {}", c.0)));
            if !d.blocked_by.is_empty() {
                facts.push(format!("blocked by {}", d.blocked_by.iter().map(|k| k.0.as_str()).collect::<Vec<_>>().join(", ")));
            }
            format!("{}\n\n{}", d.title, d.description.trim_end())
        }
        domain::Proposed::Existing { ticket, why, convoy } => {
            facts.extend([format!("existing {}", ticket.0), p.created_at.clone()]);
            p.from_ticket.iter().for_each(|t| facts.push(format!("from {}", t.0)));
            convoy.iter().for_each(|c| facts.push(format!("convoy {}", c.0)));
            format!("{why}\n\n(the ticket itself: fleetc ticket {})", ticket.0)
        }
    };
    format!("{}\n{body}\n", facts.join(" · "))
}

/// `fleetc ticket edit|comment [<KEY-N>] --body <text|-> [--why <text>] [--case <N>]` — replace the
/// ticket's description (`edit`: it goes whole, so read it first) or comment on it (`comment`). A
/// captain's edit is scoped to its convoy and says why (`--why`), and the case it settles (`--case`):
/// fleetd comments the diff on the ticket.
fn ticket_text(sub: &str, args: &[String]) -> Result<()> {
    let verb = format!("ticket {sub}");
    let usage = match sub {
        "edit" => "usage: fleetc ticket edit [<KEY-N>] [--body <text|->] [--title <t>] [--component <c>]… [--label <l>]… [--points <N>] [--priority <p>] [--fix-version <v>]… [--why <text>] [--case <N>] [--amendment <N>]".to_string(),
        _ => format!("usage: fleetc ticket {sub} [<KEY-N>] --body <text|->"),
    };
    let (key, flags) = match args.split_first() {
        Some((k, rest)) if !k.starts_with('-') => (ticket_key(k, &verb)?, rest),
        _ => (ticket_or_own(&[], &verb)?, args),
    };
    let (mut body, mut why, mut case, mut amendment) = (None, None, None, None);
    let mut fields = wire::TicketFieldsCmd {
        ticket: key.clone(),
        title: None,
        components: None,
        labels: vec![],
        points: None,
        priority: None,
        fix_versions: None,
        captain: lane_convoy(),
    };
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match (sub, flag.as_str()) {
            (_, "--body") => body = Some(body_text(take()?)?),
            ("edit", "--why") => why = Some(take()?),
            ("edit", "--amendment") => amendment = Some(take()?.trim_start_matches('#').parse::<i64>().map_err(|_| anyhow!("--amendment takes an amendment number"))?),
            ("edit", "--case") => case = Some(take()?.trim_start_matches('#').parse::<i64>().map_err(|_| anyhow!("--case takes a case number"))?),
            ("edit", "--title") => fields.title = Some(take()?),
            ("edit", "--component") => fields.components.get_or_insert_with(Vec::new).push(take()?),
            ("edit", "--label") => fields.labels.push(take()?),
            ("edit", "--points") => fields.points = Some(points_value(&take()?)?),
            ("edit", "--priority") => fields.priority = Some(take()?),
            ("edit", "--fix-version") => fields.fix_versions.get_or_insert_with(Vec::new).push(take()?),
            _ => bail!("{usage}"),
        }
    }
    let has_fields = fields.title.is_some()
        || fields.components.is_some()
        || !fields.labels.is_empty()
        || fields.points.is_some()
        || fields.priority.is_some()
        || fields.fix_versions.is_some();
    if body.is_none() && !has_fields {
        bail!("{usage}");
    }
    let captain = lane_convoy();
    if let Some(body) = body {
        if sub == "edit" && captain.is_some() && why.is_none() {
            bail!("a captain's or navigator's edit says why it keeps the ticket's behaviour and spirit (--why)");
        }
        let navigator = is_navigator();
        submit(&format!("/ticket-{sub}"), &wire::TicketTextCmd { ticket: key, body, captain, why, case, amendment, navigator })?;
    }
    if has_fields {
        submit("/ticket-fields", &fields)?;
    }
    Ok(())
}

/// The convoy of the captain running fleetc (`FLEET_CONVOY`, no ticket of its own); `None` otherwise.
fn captain_convoy() -> Option<String> {
    (!is_navigator()).then(lane_convoy).flatten()
}

fn lane_convoy() -> Option<String> {
    own("FLEET_TICKET").is_none().then(|| own("FLEET_CONVOY")).flatten()
}

fn is_navigator() -> bool {
    own("FLEET_COG").as_deref() == Some("navigator")
}

/// `fleetc ticket block|unblock <KEY-N> --by <KEY-N>` — add or remove the edge "the first ticket is
/// blocked by the second"; `relate|unrelate <KEY-N> --to <KEY-N>` — relate the two, or stop.
fn ticket_link(sub: &str, args: &[String]) -> Result<()> {
    // Dropping a blocker reorders the line: the operator's call, the admiral's, or a captain's
    // within its convoy (fleetd holds it to its convoy), never a builder's.
    if sub == "unblock" && in_cog() && lane_convoy().is_none() {
        bail!("a cog doesn't remove a blocker — escalate it for the operator");
    }
    let verb = format!("ticket {sub}");
    let (link, flag) = match sub {
        "block" | "unblock" => ("blocked-by".to_string(), "--by"),
        "duplicate" | "unduplicate" => ("duplicates".to_string(), "--of"),
        "link" | "unlink" => match args.iter().position(|a| a == "--type").and_then(|i| args.get(i + 1)) {
            Some(t) => (format!("type:{t}"), "--to"),
            None => bail!("usage: fleetc ticket {sub} <KEY-N> --to <KEY-N> --type <the tracker's link type>"),
        },
        _ => ("relates".to_string(), "--to"),
    };
    let pluck = |args: Vec<String>, flag: &str| -> (Vec<String>, Option<String>) {
        match args.iter().position(|a| a == flag) {
            Some(i) => (args.iter().enumerate().filter(|(j, _)| *j != i && *j != i + 1).map(|(_, a)| a.clone()).collect(), args.get(i + 1).cloned()),
            None => (args, None),
        }
    };
    let (args, _) = pluck(args.to_vec(), "--type");
    let (args, why) = pluck(args, "--why");
    let (ticket, other) = match args.as_slice() {
        [key, f, other] if f == flag => (ticket_key(key, &verb)?, ticket_key(other, &verb)?),
        _ => bail!("usage: fleetc ticket {sub} <KEY-N> {flag} <KEY-N>"),
    };
    let on = !sub.starts_with("un");
    let captain = lane_convoy();
    if captain.is_some() && link == "blocked-by" && why.as_deref().is_none_or(|w| w.trim().is_empty()) {
        bail!("a captain's or navigator's edge says why it keeps the path sound (--why)");
    }
    submit("/ticket-link", &wire::TicketLinkCmd { ticket, other, link, on, captain, why, navigator: is_navigator() })
}

/// `fleetc ticket sprint <KEY-N>` — move the ticket into the active sprint; `backlog <KEY-N>` — back
/// to the backlog. The operator's, the shipwright's or the admiral's: never a cog's.
fn ticket_sprint(sub: &str, args: &[String]) -> Result<()> {
    if in_cog() {
        bail!("a cog doesn't move tickets between sprints — propose it for the operator");
    }
    let [key] = args else { bail!("usage: fleetc ticket {sub} <KEY-N>") };
    submit("/ticket-sprint", &wire::TicketSprintCmd { ticket: ticket_key(key, &format!("ticket {sub}"))?, active: sub == "sprint" })
}

/// `fleetc ticket epic <KEY-N> <EPIC>` — move the ticket under the epic in the tracker. Its convoy
/// is apart: a convoy may group tickets of several epics (`convoy add`). The operator's, the
/// shipwright's or the admiral's: never a cog's.
fn ticket_epic(args: &[String]) -> Result<()> {
    if in_cog() {
        bail!("a cog doesn't move tickets between epics — propose it for the operator");
    }
    let [key, epic] = args else { bail!("usage: fleetc ticket epic <KEY-N> <EPIC>") };
    submit("/ticket-epic", &wire::TicketEpicCmd { ticket: ticket_key(key, "ticket epic")?, epic: epic.clone() })
}

/// A `--points` value: a whole number of story points.
fn points_value(v: &str) -> Result<u32> {
    v.parse().map_err(|_| anyhow!("--points takes a whole number, got {v:?}"))
}

/// A `--body` value: as given, or stdin's whole text for `-`.
fn body_text(body: String) -> Result<String> {
    if body != "-" {
        return Ok(body);
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
    Ok(text)
}

/// POST `body` to fleetd and print its reply body (an action whose reply is the result).
fn post_and_print<T: serde::Serialize>(path: &str, body: &T) -> Result<()> {
    let socket = socket();
    let (code, resp) = wire::post_json(&socket, path, body)?;
    if code != 200 {
        bail!("fleetd ({code}): {resp}");
    }
    println!("{resp}");
    Ok(())
}

/// Parse `--iid <N>` from a verb's args — in a cog, its own MR when omitted.
fn require_iid(args: &[String], verb: &str) -> Result<i64> {
    let mut iid = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--iid" => iid = Some(it.next().cloned().ok_or_else(|| anyhow!("--iid needs a value"))?),
            other => bail!("{verb}: unknown flag {other:?}"),
        }
    }
    let iid = iid.map(|i| i.parse().map_err(|_| anyhow!("{verb}: --iid must be an integer, got {i:?}"))).transpose()?;
    iid_or_own(iid, verb)
}

/// `fleetc settings [list | set <key> <value> | env <kind>]` — read or overwrite the live config
/// levers (the fleet.toml overridable subset). `list` (the default) shows each lever's effective
/// value + source; `set` overwrites one lever and fleetd picks it up next tick (no restart). Its key
/// and type are validated server-side before the value is absorbed. `env` prints the `KEY=VAL ` prefix
/// fleetd launches a cog kind with (its provider's env, values included), to launch one by hand.
fn settings(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") | None => settings_list(),
        Some("set") => {
            let key = args.get(1).cloned().ok_or_else(|| anyhow!("settings set needs <key> <value>"))?;
            let value = args.get(2).cloned().ok_or_else(|| anyhow!("settings set {key} needs a <value>"))?;
            submit("/settings", &wire::SettingCmd { key, value })
        }
        Some("env") => {
            let kind = args.get(1).ok_or_else(|| anyhow!("settings env needs a cog kind"))?;
            let kind = CrewKind::parse(kind).ok_or_else(|| anyhow!("settings env: invalid cog kind {kind:?}"))?;
            let (code, body) = wire::get_json(&socket(), &format!("/settings-env?kind={}", kind.as_str()))?;
            anyhow::ensure!(code == 200, "fleetd ({code}): {body}");
            println!("{body}");
            Ok(())
        }
        Some(other) => bail!("usage: fleetc settings [list | set <key> <value> | env <kind>]  (got {other:?})"),
    }
}

/// `fleetc project` — print the project checkout's path (fleet.toml `[project] path`, as fleetd
/// resolved it). How skills (fleet-berth) find the project from any cwd, for anyone.
fn project() -> Result<()> {
    let socket = socket();
    let (code, body) = wire::get_json(&socket, "/project")?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    println!("{body}");
    Ok(())
}

/// `fleetc settings list` — fetch every live lever's effective value + source and render a table.
fn settings_list() -> Result<()> {
    let socket = socket();
    let (code, body) = wire::get_json(&socket, "/settings")?;
    if code != 200 {
        bail!("fleetd ({code}): {body}");
    }
    print!("{}", render_settings(&body)?);
    Ok(())
}

/// Render the `[{key, value, source}]` settings JSON as a human table (generic — no domain dep).
fn render_settings(json: &str) -> Result<String> {
    let levers: serde_json::Value = serde_json::from_str(json)?;
    let levers = levers.as_array().ok_or_else(|| anyhow!("expected a settings array"))?;
    let cell = |l: &serde_json::Value, k: &str| l.get(k).and_then(|v| v.as_str()).unwrap_or("-").to_string();
    let mut out = format!("{:<19} {:<10} {}\n", "LEVER", "VALUE", "SOURCE");
    for l in levers {
        out += &format!("{:<19} {:<10} {}\n", cell(l, "key"), cell(l, "value"), cell(l, "source"));
    }
    Ok(out)
}

/// `fleetc cost` — roll up spend by role from the telemetry DB (read-only, so it works while
/// fleetd writes). A one-off `claude` (no attribution) rolls up under `interactive`.
/// `--since <RFC3339>` windows it; default = all time.
fn cost(args: &[String]) -> Result<()> {
    let mut since = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut take = || it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--since" => since = Some(take()?),
            other => bail!("unknown flag: {other}"),
        }
    }
    let db = project_dir().telemetry_db();
    let since = since.unwrap_or_default();

    let store = match ledger::telemetry::TelemetryStore::open_readonly(&db) {
        Ok(s) => s,
        Err(_) => {
            println!("no telemetry recorded yet ({db})");
            return Ok(());
        }
    };
    let rows = store.cost_by_role(&since)?;
    if rows.is_empty() {
        println!("no telemetry in range");
        return Ok(());
    }
    let total: f64 = rows.iter().map(|(_, c)| c).sum();
    for (role, cost) in &rows {
        println!("{role:<14} ${cost:>10.4}");
    }
    println!("{:-<27}", "");
    println!("{:<14} ${total:>10.4}", "TOTAL");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::ports::Ledger;

    #[test]
    fn the_memory_prints_as_the_toml_it_sets_back_from() {
        let refused = "[[refused]]\nid = \"batch-create\"\nwhat = \"`POST /v1/batch`, or any batch create.\"\nwhy = \"One at a time.\"\nruling = \"Operator, 2026-11-09.\"\n";
        let mut m: domain::Memory = toml::from_str(refused).unwrap();
        m.rulings.push(domain::StandingRuling {
            id: "rev-race".into(),
            when: "Master took the \"Rev N\" rows.".into(),
            then: "Re-stamp:\nas your own fix.".into(),
            why: "Bookkeeping.".into(),
            ruling: "Operator.".into(),
        });
        let all = render_memory(&m, Part::All).unwrap();
        assert_eq!(toml::from_str::<domain::Memory>(&all).unwrap(), m, "it sets back as it is");
        let rulings = render_memory(&m, Part::Rulings).unwrap();
        assert!(rulings.contains("[[ruling]]") && !rulings.contains("[[refused]]"));
        let none = render_memory(&domain::Memory::default(), Part::All).unwrap();
        assert!(none.contains("Nothing is refused") && toml::from_str::<domain::Memory>(&none).unwrap() == domain::Memory::default());
    }

    #[test]
    fn full_dump_heads_every_table_and_cuts_the_event_log() {
        let script = full_dump("events\ntickets\n");
        assert!(script.contains("'── tickets · ' || count(*) || ' rows' FROM \"tickets\""), "{script}");
        assert!(script.contains("SELECT * FROM \"tickets\";"));
        assert!(script.contains("ORDER BY seq DESC LIMIT 50;") && script.contains("rows (newest 50)"));
        assert_eq!(script.matches(".mode box --wrap 60").count(), 2);
    }

    #[test]
    fn verb_usage_is_every_form_of_that_verb() {
        let ci = verb_usage("ci").unwrap();
        assert!(ci.starts_with("usage: fleetc") && ci.contains("fleetc ci       [--iid <N>]"), "{ci}");
        assert_eq!(ci.lines().count(), 2, "the header + its one form");
        assert_eq!(verb_usage("convoy").unwrap().lines().count(), 4, "the header + its three lines");
        assert!(!verb_usage("ticket").unwrap().contains("fleetc propose"), "only that verb");
        assert_eq!(verb_usage("nope"), None);
    }

    #[test]
    fn a_proposal_renders_its_provenance_then_its_body() {
        let proposal = |id, proposed| domain::Proposal {
            id: domain::ProposalId(id),
            from_ticket: Some(domain::TicketKey("PROJ-1".into())),
            proposed,
            created_at: "t".into(),
            ended_at: None,
            accepted_as: None,
        };
        let new = proposal(3, domain::Proposed::New(domain::TicketDraft {
            title: "Retry the flaky upload".into(),
            kind: "bug".into(),
            description: "## Context\nIt flakes.\n".into(),
            convoy: Some(domain::ConvoyKey("PROJ-9".into())),
            blocked_by: vec![],
            labels: vec![],
            components: vec![],
            points: None,
            priority: None,
            fix_versions: vec![],
        }));
        let existing = proposal(4, domain::Proposed::Existing {
            ticket: domain::TicketKey("PROJ-7".into()),
            why: "blocks the merge".into(),
            convoy: Some(domain::ConvoyKey("PROJ-9".into())),
        });
        assert_eq!(render_proposal(&new), "proposal 3 · bug · t · from PROJ-1 · convoy PROJ-9\nRetry the flaky upload\n\n## Context\nIt flakes.\n");
        assert_eq!(render_proposal(&existing), "proposal 4 · existing PROJ-7 · t · from PROJ-1 · convoy PROJ-9\nblocks the merge\n\n(the ticket itself: fleetc ticket PROJ-7)\n");
        assert_eq!(
            render_proposals(&[new, existing]),
            "3    PROJ-1       PROJ-9       bug    Retry the flaky upload\n4    PROJ-1       PROJ-9       exists PROJ-7 · blocks the merge\n"
        );
        assert_eq!(render_proposals(&[]), "no open proposals\n");
    }

    #[test]
    fn a_convoys_proposals_are_those_bound_for_it_or_raised_from_its_tickets() {
        let (nine, eight) = (domain::ConvoyKey("PROJ-9".into()), domain::ConvoyKey("PROJ-8".into()));
        let proposal = |id, from: &str, convoy: Option<&domain::ConvoyKey>| domain::Proposal {
            id: domain::ProposalId(id),
            from_ticket: Some(domain::TicketKey(from.into())),
            proposed: domain::Proposed::Existing { ticket: domain::TicketKey("PROJ-7".into()), why: "w".into(), convoy: convoy.cloned() },
            created_at: "t".into(),
            ended_at: None,
            accepted_as: None,
        };
        let ticket = |key: &str, convoy: Option<&domain::ConvoyKey>| domain::Ticket {
            key: domain::TicketKey(key.into()),
            convoy: convoy.cloned(),
            held: false,
            created_at: "t".into(),
            blocked_by: vec![],
            title: None,
            assignee: None,
            status: None,
            synced_at: None,
        };
        let board = [ticket("PROJ-1", Some(&nine)), ticket("PROJ-2", Some(&eight))];
        let ps = vec![proposal(1, "PROJ-1", None), proposal(2, "PROJ-2", Some(&nine)), proposal(3, "PROJ-2", None), proposal(4, "PROJ-3", Some(&eight))];
        let ids: Vec<i64> = bound_for(ps, &board, &nine).iter().map(|p| p.id.0).collect();
        assert_eq!(ids, [1, 2], "raised from its ticket, or bound for it");
    }

    /// The import tests run one at a time: they bind sockets and spawn `sqlite3`, and on macOS a
    /// child forked between a socket's creation and its close-on-exec flag keeps it listening — so a
    /// "crash-leftover" socket would answer as a live fleetd.
    static IMPORT: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A throwaway project folder with a populated `.fleet/ledger.db`.
    fn project(tag: &str) -> (project::Project, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("fleetc-import-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".fleet")).unwrap();
        let p = project::Project { root: root.clone() };
        let db = ledger::SqliteLedger::open(&p.ledger()).unwrap();
        db.setting_set("poll_secs", "7").unwrap();
        (p, root)
    }

    #[test]
    fn import_restores_a_snapshot_and_drops_the_stale_wal() {
        let _one = IMPORT.lock().unwrap_or_else(|e| e.into_inner());
        let (p, root) = project("ok");
        let export = root.join("snapshot.db");
        ledger::snapshot(&p.ledger(), &export.to_string_lossy()).unwrap();
        ledger::SqliteLedger::open(&p.ledger()).unwrap().setting_set("poll_secs", "99").unwrap(); // the state moves on
        std::fs::write(format!("{}-wal", p.ledger()), b"stale").unwrap();
        std::os::unix::net::UnixListener::bind(p.socket()).map(drop).unwrap(); // a crash-leftover socket file

        import_into(&p, &export).unwrap();
        assert!(!std::path::Path::new(&format!("{}-wal", p.ledger())).exists(), "the stale WAL is gone");
        let restored = ledger::SqliteLedger::open_readonly(&p.ledger()).unwrap();
        assert_eq!(restored.setting_get("poll_secs").unwrap().as_deref(), Some("7"), "back to the snapshot");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn import_refuses_while_fleetd_answers_or_on_another_schema() {
        let _one = IMPORT.lock().unwrap_or_else(|e| e.into_inner());
        let (p, root) = project("refuse");
        let export = root.join("snapshot.db");
        ledger::snapshot(&p.ledger(), &export.to_string_lossy()).unwrap();

        let listening = std::os::unix::net::UnixListener::bind(p.socket()).unwrap(); // fleetd "running"
        let e = import_into(&p, &export).unwrap_err().to_string();
        assert!(e.contains("fleetd is running"), "{e}");
        drop(listening);
        let _ = std::fs::remove_file(p.socket());

        let other = rusqlite_version(&export, ledger::SCHEMA_VERSION + 1);
        let e = import_into(&p, &export).unwrap_err().to_string();
        assert!(e.contains(&format!("schema v{other}")), "{e}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn import_takes_an_older_snapshot_and_opening_it_migrates() {
        let _one = IMPORT.lock().unwrap_or_else(|e| e.into_inner());
        let (p, root) = project("older");
        let export = root.join("snapshot.db");
        ledger::snapshot(&p.ledger(), &export.to_string_lossy()).unwrap();
        let v1 = "ALTER TABLE ship_snapshots DROP COLUMN total_threads; ALTER TABLE ship_snapshots DROP COLUMN blocked_by_json; \
                  ALTER TABLE ships DROP COLUMN rounds; ALTER TABLE inspections DROP COLUMN case_id; ALTER TABLE ship_snapshots DROP COLUMN threads_changed_at; DROP INDEX convoy_no; ALTER TABLE convoys DROP COLUMN no; ALTER TABLE convoys DROP COLUMN goal; ALTER TABLE convoys DROP COLUMN standing; ALTER TABLE convoys DROP COLUMN delegation; ALTER TABLE cases DROP COLUMN ruled_by; ALTER TABLE ship_snapshots DROP COLUMN approved_at; ALTER TABLE ships DROP COLUMN trials; ALTER TABLE ship_snapshots DROP COLUMN notes; ALTER TABLE ship_snapshots DROP COLUMN head_changed_at; PRAGMA user_version = 1;";
        assert!(std::process::Command::new("sqlite3").arg(&export).arg(v1).status().unwrap().success());

        import_into(&p, &export).unwrap();
        assert_eq!(ledger::schema_version(&p.ledger()).unwrap(), 1);
        drop(ledger::SqliteLedger::open(&p.ledger()).unwrap());
        assert_eq!(ledger::schema_version(&p.ledger()).unwrap(), ledger::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Re-stamp a database file's schema version (simulating an export from another build).
    fn rusqlite_version(path: &std::path::Path, v: i64) -> i64 {
        let out = std::process::Command::new("sqlite3").arg(path).arg(format!("PRAGMA user_version = {v};")).output().unwrap();
        assert!(out.status.success());
        v
    }

    #[test]
    fn renders_a_case_on_a_line_each_or_in_full() {
        use domain::{Case, CaseId, Inspection, Ruling, SessionId, TicketKey, Verdict};
        let case = Case {
            id: CaseId(12),
            ticket: TicketKey("PROJ-1".into()),
            convoy: None,
            session: Some(SessionId(3)),
            cog: Some(CrewKind::Worker),
            question: "Which auth\n  does it take?".into(),
            raised_at: "t1".into(),
            reports: 3,
            ruling: None,
            recommendation: None,
            settled_at: None,
        };
        let verdict = |v| Inspection {
            session: SessionId(3),
            case: Some(CaseId(12)),
            reported_at: "t1".into(),
            verdict: v,
            body: "**Verdict:** REFUTE — the canon answers it\n- **Recommendation:** op1 — take Rev 4 (ADD §5)".into(),
            inspected_at: "t2".into(),
        };
        let refuted = render_case(&case, Some(&verdict(Verdict::Refute)), false);
        assert_eq!(
            refuted,
            "case #12 · PROJ-1 · worker · refuted · raised t1 · 3 reports\n  asked:   Which auth does it take?\n  verdict: REFUTE — the canon answers it\n  way out: op1 — take Rev 4 (ADD §5)\n"
        );
        let ruling = Ruling { question: "Which auth?".into(), answer: "Rev 4's.".into(), ruled_at: "t3".into(), by: domain::Ruler::Operator };
        let ruled = Case { ruling: Some(ruling.clone()), ..case.clone() };
        let line = render_case(&ruled, Some(&verdict(Verdict::Confirm)), false);
        assert!(line.contains(" · ruled · ") && line.ends_with("  ruling:  Which auth? → Rev 4's.\n") && !line.contains("way out"), "{line}");
        let full = render_case(&ruled, Some(&verdict(Verdict::Confirm)), true);
        assert!(full.contains("\nverdict (CONFIRM, t2):\n**Verdict:**") && full.ends_with("\nruling (t3):\nQ: Which auth?\nA: Rev 4's.\n"), "{full}");
        let recommended = Case {
            recommendation: Some(domain::Recommendation { body: "Narrow AC3\n  to the admin route.".into(), recommended_at: "t2".into() }),
            ..case.clone()
        };
        let line = render_case(&recommended, Some(&verdict(Verdict::Confirm)), false);
        assert!(line.ends_with("  recommends: Narrow AC3 to the admin route.\n"), "{line}");
        let full = render_case(&recommended, Some(&verdict(Verdict::Confirm)), true);
        assert!(full.ends_with("\nrecommendation (t2, the captain's):\nNarrow AC3\n  to the admin route.\n"), "{full}");
        let captains = Case { ruling: Some(Ruling { by: domain::Ruler::Captain, ..ruling }), ..case };
        let line = render_case(&captains, Some(&verdict(Verdict::Confirm)), false);
        assert!(line.ends_with("  ruling (captain's):  Which auth? → Rev 4's.\n"), "{line}");
        let full = render_case(&captains, Some(&verdict(Verdict::Confirm)), true);
        assert!(full.ends_with("\nruling (t3, the captain's):\nQ: Which auth?\nA: Rev 4's.\n"), "{full}");
    }

    #[test]
    fn renders_a_ticket_as_text() {
        let d = serde_json::json!({
            "ticket": {"key": "ARMT-4", "title": "Add neg", "status": "todo", "assignee": null, "convoy": "ARMT-1", "blocked_by": ["ARMT-3"]},
            "kind": "story",
            "description": "## Outcome\n\nneg works.\n"
        });
        assert_eq!(render_ticket(&d), "ARMT-4 · story · todo\nAdd neg\nconvoy ARMT-1 · blocked by ARMT-3\n\n## Outcome\n\nneg works.\n");
        let mut related = d.clone();
        related["related"] = serde_json::json!(["ARMT-7", "ARMT-8"]);
        assert!(render_ticket(&related).contains("convoy ARMT-1 · blocked by ARMT-3 · relates to ARMT-7, ARMT-8\n"));
        let mut fields = d.clone();
        fields["points"] = serde_json::json!(3);
        fields["components"] = serde_json::json!(["docs"]);
        fields["ticket"]["labels"] = serde_json::json!(["math"]);
        fields["duplicates"] = serde_json::json!(["ARMT-2"]);
        fields["priority"] = serde_json::json!("Major");
        fields["fix_versions"] = serde_json::json!(["v1"]);
        fields["sprints"] = serde_json::json!(["Sprint 20"]);
        fields["links"] = serde_json::json!([{"verb": "split to", "other": "ARMT-9"}]);
        let text = render_ticket(&fields);
        assert!(text.starts_with("ARMT-4 · story · todo · priority Major · 3 points\n"), "{text}");
        assert!(text.contains("duplicates ARMT-2 · components docs · labels math · fix version v1 · sprint Sprint 20 · split to ARMT-9\n"), "{text}");
    }
    use domain::{EntityKind, Event, EventKind, Seq};

    fn tick(payload: serde_json::Value) -> Event {
        Event {
            seq: Seq(1),
            created_at: "t1".into(),
            kind: EventKind::TickRan,
            entity_kind: EntityKind::Ticker,
            entity_ref: "reconcile".into(),
            payload,
        }
    }

    #[test]
    fn render_plan_lists_dry_run_actions_with_ticket_or_convoy() {
        let out = render_plan(&tick(serde_json::json!({
            "dry_run": true,
            "planned": [
                { "action": "spawn", "ticket": "PROJ-1", "kind": "worker" },
                { "action": "launch_captain", "convoy": "PROJ-100" },
            ]
        })));
        assert!(out.contains("(dry-run)"));
        assert!(out.contains("spawn") && out.contains("PROJ-1") && out.contains("worker"));
        assert!(out.contains("launch_captain") && out.contains("PROJ-100"), "convoy actions render too");
    }

    #[test]
    fn require_ticket_rejects_flags_and_non_tickets() {
        assert_eq!(require_ticket(&["PROJ-123".into()], "anchor").unwrap(), "PROJ-123");
        // a mistyped flag swallowed as a "ticket" is the bug — must error, not no-op.
        let e = require_ticket(&["--cog".into()], "anchor").unwrap_err().to_string();
        assert!(e.contains("unexpected flag"), "{e}");
        // typos fail loudly too.
        assert!(require_ticket(&["proj-5".into()], "sink").is_err(), "lowercase");
        assert!(require_ticket(&["PROJ-".into()], "sink").is_err(), "no number");
        assert!(require_ticket(&["PROJ-12x".into()], "sink").is_err(), "trailing junk");
        assert!(require_ticket(&[], "weigh").is_err(), "missing");
    }

    #[test]
    fn require_cog_target_validates_cog_and_per_cog_key() {
        let a = |args: &[&str]| {
            require_cog_target(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "anchor")
        };
        // valid: each cog with its right key.
        assert_eq!(a(&["--cog", "worker", "--ticket", "PROJ-1"]).unwrap().cog, "worker");
        assert_eq!(
            a(&["--cog", "captain", "--convoy", "PROJ-100"]).unwrap().convoy.as_deref(),
            Some("PROJ-100")
        );
        assert!(a(&["--cog", "lookout"]).unwrap().ticket.is_none());
        // errors — all loud, never silent.
        assert!(a(&["--ticket", "PROJ-1"]).is_err(), "missing --cog");
        assert!(a(&["--cog", "worker"]).is_err(), "worker needs --ticket");
        assert!(a(&["--cog", "captain"]).is_err(), "captain needs --convoy");
        assert!(a(&["--cog", "lookout", "--ticket", "PROJ-1"]).is_err(), "lookout takes no key");
        assert!(a(&["--cog", "worker", "--convoy", "PROJ-100"]).is_err(), "worker can't use --convoy");
        assert!(a(&["--cog", "foreman", "--ticket", "PROJ-1"]).is_err(), "unknown cog");
        // anchor/weigh reach a ticketed cog only through its ticket.
        let t = |args: &[&str]| ticketless_target(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "anchor");
        assert!(t(&["--cog", "lookout"]).is_ok());
        assert!(t(&["--cog", "worker", "--ticket", "PROJ-1"]).unwrap_err().to_string().contains("fleetc anchor <KEY-N>"));
    }

    #[test]
    fn the_convoy_table_names_the_goal_and_stars_its_critical_path() {
        let view = r#"{"convoy":"PROJ-100","goal":"PROJ-2","tickets":[
            {"key":"PROJ-1","status":"done","critical":true,"waiting_on":[]},
            {"key":"PROJ-2","status":"todo","critical":true,"waiting_on":["PROJ-1"]},
            {"key":"PROJ-3","status":"todo","waiting_on":[]},
            {"key":"PROJ-4","status":"todo","classification":"ally","ally":"assigned to Morgan","waiting_on":[]}]}"#;
        let out = render_convoy_table(view).unwrap();
        assert!(out.starts_with("goal PROJ-2 · * on its critical path (2)\n"), "{out}");
        assert!(out.contains("\nPROJ-1*      done") && out.contains("\nPROJ-3       todo"), "{out}");
        assert!(out.contains("\nPROJ-4       todo         ally") && out.trim_end().ends_with("ally, assigned to Morgan"), "{out}");
        let none = render_convoy_table(r#"{"convoy":"PROJ-100","tickets":[]}"#).unwrap();
        assert!(none.starts_with("no goal: no critical path\n"), "{none}");
        let standing = render_convoy_table(r#"{"convoy":"PROJ-100","standing":true,"tickets":[]}"#).unwrap();
        assert!(standing.starts_with("standing: fleet-wide work, never delivered — never close it\nno goal"), "{standing}");
    }

    #[test]
    fn render_convoy_list_shows_each_convoy_then_its_open_tickets() {
        let convoys = [(
            2,
            "PROJ-100".to_string(),
            "Seed".to_string(),
            vec![
                ("PROJ-1".to_string(), "in_qa".to_string(), Some("feature/PROJ-1-seed".to_string()), "Seed the quorum".to_string()),
                ("PROJ-2".to_string(), "todo".to_string(), None, "Roll it out".to_string()),
            ],
        )];
        let out = render_convoy_list(&convoys);
        assert!(out.starts_with("#2 PROJ-100  Seed\n  PROJ-1 "), "{out}");
        assert!(out.contains("feature/PROJ-1-seed") && out.contains("Seed the quorum\n"), "{out}");
        assert!(out.lines().nth(2).is_some_and(|l| l.contains("PROJ-2") && l.contains(" - ")), "{out}");
        assert_eq!(render_convoy_list(&[]), "no active convoys\n");
    }

    #[test]
    fn a_convoy_is_named_by_its_key_or_its_number() {
        assert_eq!((convoy_no("2"), convoy_no("#12")), (Some(2), Some(12)));
        assert_eq!((convoy_no("PROJ-2"), convoy_no("#"), convoy_no("2a"), convoy_no("")), (None, None, None, None));
        assert_eq!(convoy_key("PROJ-100", "t").unwrap(), "PROJ-100", "a key needs no ledger");
    }

    #[test]
    fn render_plan_history_shows_the_first_plan_whole_then_each_change_as_a_diff() {
        let out = render_plan_history(
            "PROJ-100",
            &[("t1", Some("seed\nquorums\n")), ("t2", Some("seed\nquorums\nrollout\n")), ("t3", None)],
        );
        assert!(out.starts_with("── t1  set\nseed\nquorums\n"), "{out}");
        assert!(out.contains("── t2  changed\n") && out.contains("+rollout\n") && !out.contains("-seed"), "{out}");
        assert!(out.ends_with("── t3  cleared\n"), "{out}");
        assert_eq!(render_plan_history("PROJ-100", &[]), "PROJ-100: no plan set\n");
    }

    #[test]
    fn render_plan_notes_an_empty_plan() {
        assert!(render_plan(&tick(serde_json::json!({ "dry_run": true, "planned": [] })))
            .contains("nothing to do"));
    }

    #[test]
    fn render_plan_marks_live_applied_and_failed() {
        let out = render_plan(&tick(serde_json::json!({
            "dry_run": false,
            "applied": [ { "action": "reap", "ticket": "PROJ-2" } ],
            "failed": [ { "action": { "action": "spawn", "ticket": "PROJ-3" }, "error": "no worktree" } ]
        })));
        assert!(out.contains("(live)"));
        assert!(out.contains("✓") && out.contains("reap") && out.contains("PROJ-2"));
        assert!(out.contains("✗") && out.contains("PROJ-3") && out.contains("no worktree"));
    }

    fn sess(kind: CrewKind, ticket: Option<&str>, convoy: Option<&str>, worktree: &str, hid: Option<&str>) -> domain::Session {
        domain::Session {
            id: domain::SessionId(1),
            kind,
            ticket: ticket.map(|t| domain::TicketKey(t.into())),
            convoy: convoy.map(|c| domain::ConvoyKey(c.into())),
            worktree_path: worktree.into(),
            tmux_session: "x".into(),
            harness_session_id: hid.map(Into::into),
            created_at: "t".into(),
            ended_at: None,
            anchored_at: None,
            ship: None,
        }
    }

    #[test]
    fn transcript_path_uses_the_stored_session_id() {
        // A non-existent worktree → canonicalize falls back to the raw path, encoded `/`→`-`.
        let s = sess(CrewKind::Worker, Some("PROJ-1"), None, "/wt/PROJ-1", Some("abc-123"));
        let got = transcript_path(&s).unwrap();
        let want = format!("{}/.claude/projects/-wt-PROJ-1/abc-123.jsonl", std::env::var("HOME").unwrap());
        assert_eq!(got.to_string_lossy(), want);
    }

    #[test]
    fn matches_target_keys_on_ticket_convoy_or_ship() {
        let ct = |cog: &str, ticket: Option<&str>, convoy: Option<&str>| wire::CogTarget {
            cog: cog.into(),
            ticket: ticket.map(Into::into),
            convoy: convoy.map(Into::into),
            iid: None,
        };
        assert!(matches_target(&sess(CrewKind::Worker, Some("PROJ-1"), None, "/wt", None), &ct("worker", Some("PROJ-1"), None), None));
        assert!(!matches_target(&sess(CrewKind::Worker, Some("PROJ-2"), None, "/wt", None), &ct("worker", Some("PROJ-1"), None), None));
        assert!(matches_target(&sess(CrewKind::Captain, None, Some("PROJ-100"), "/project", None), &ct("captain", None, Some("PROJ-100")), None));
        let lookout = domain::Session { ship: Some(domain::ShipId(3)), ..sess(CrewKind::Lookout, None, None, "/project", None) };
        assert!(matches_target(&lookout, &ct("lookout", None, None), None), "no MR named: any lookout");
        assert!(matches_target(&lookout, &ct("lookout", None, None), Some(&domain::ShipId(3))));
        assert!(!matches_target(&lookout, &ct("lookout", None, None), Some(&domain::ShipId(4))));
    }

    #[test]
    fn parse_send_takes_the_target_flags_and_the_message_positional() {
        let a = |args: &[&str]| parse_send(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let p = a(&["--cog", "worker", "--ticket", "PROJ-1", "handle the edge case"]).unwrap();
        assert_eq!(
            (p.target.cog.as_str(), p.target.ticket.as_deref(), p.target.convoy, p.message.as_str()),
            ("worker", Some("PROJ-1"), None, "handle the edge case")
        );
        // a lookout takes the message, with or without its MR.
        assert_eq!(a(&["--cog", "lookout", "look again"]).unwrap().message, "look again");
        assert_eq!(a(&["--cog", "lookout", "--iid", "7", "look again"]).unwrap().target.iid, Some(7));
        assert!(a(&["--cog", "worker", "--ticket", "PROJ-1", "--iid", "7", "hi"]).is_err(), "--iid is a lookout's");
        assert!(a(&["--cog", "boatswain", "--ticket", "PROJ-1", "rule"]).is_ok(), "a boatswain by its ticket");
        // errors: missing message, bad target shape, and an unquoted (second) positional.
        assert!(a(&["--cog", "lookout"]).is_err(), "needs a message");
        assert!(a(&["--cog", "worker", "hi"]).is_err(), "worker needs --ticket");
        assert!(a(&["--cog", "lookout", "two", "words"]).is_err(), "unquoted message → extra arg");
    }

    #[test]
    fn render_settings_tabulates_lever_value_and_source() {
        let out = render_settings(
            r#"[{"key":"dry_run","value":"true","source":"setting"},{"key":"poll_secs","value":"5","source":"config"}]"#,
        )
        .unwrap();
        assert!(out.contains("LEVER") && out.contains("VALUE") && out.contains("SOURCE"));
        assert!(out.contains("dry_run") && out.contains("true") && out.contains("setting"));
        assert!(out.contains("poll_secs") && out.contains("config"));
    }
}
