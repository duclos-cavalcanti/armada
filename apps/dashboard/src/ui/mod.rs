//! The render layer — tab strip, per-tab panes, footer, and the notice and help over them. Pure read over `App`
//! (and its `Fleet` view model); every pane is a header + a list of rows with the
//! focused row highlighted. A plain `Paragraph` per pane, scrolled just enough to keep the
//! cursor row in view (the Log pane is the long one).

use crate::source::{Branch, Charted, CogRow, LandingRow, OrderRow, Phase, ShipRow};
use crate::{App, Pane, TabId};
use domain::{Convoy, Event, HealthCheck, HealthStatus, PipelineStatus, Proposal, Proposed, ShipSnapshot, Ticket};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Tabs};
use ratatui::Frame;

/// How long a notice stays up.
const NOTICE_SECS: u64 = 5;

/// Top-level renderer: tab strip, the active tab's body, footer, then the notice and help over them.
pub fn render(f: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0), Constraint::Length(1)])
        .split(f.area());

    render_tab_strip(f, chunks[0], app);
    render_body(f, chunks[1], app);
    render_footer(f, chunks[2], app);
    render_notice(f, chunks[1], app);
    if app.health {
        render_health(f, app);
    }
    if app.help {
        render_help(f);
    }
}

/// The keys that work everywhere, one per line: `?` shows them over the dashboard, then each pane's.
const HELP: &[(&str, &str)] = &[
    ("q / Esc", "quit"),
    ("r", "refresh"),
    ("Tab / S-Tab", "next / previous tab"),
    ("↑↓ ^n^p 1-6", "focus a pane"),
    ("j / k", "row down / up"),
    ("h / l", "turn a pane to the next one in its slot: dispatch → hands → proposals → held, workers ↔ hands"),
    ("space", "zoom the focused pane"),
    ("c", "show only the critical paths' work"),
    ("u", "hide the anchored convoys and their work"),
    ("y / Y", "yank the pane / the page"),
    ("!", "the health check"),
    ("?", "this help"),
];

/// Each pane's keys, acting on its focused row (`handler.sh` maps them). The pane titles name none.
const PANE_KEYS: &[(&str, &str)] = &[
    ("Convoys", "enter its captain · t its epic · a admiral"),
    ("Charts", "enter its captain · t its epic; on a boatswain: enter its pane · t its ticket"),
    ("Proposals", "enter read it · a accept · d drop"),
    ("Held", "enter its boatswain · t its ticket · w weigh it"),
    ("Dispatch", "t its ticket"),
    ("Workers/Hands", "enter its cog · t ticket · m MR · v verdict · a admiral"),
    ("Merge", "enter its sailor · t ticket · m MR · v verdict · a admiral"),
    ("Reviews", "enter its lookout · m MR"),
];

/// A popup centred over the dashboard, at most `w` wide and as tall as its lines.
fn popup(f: &mut Frame, title: &str, lines: Vec<Line>, w: u16) {
    let area = f.area();
    let (w, h) = (area.width.min(w), (lines.len() as u16 + 2).min(area.height));
    let rect = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title.to_string())), rect);
}

fn render_health(f: &mut Frame, app: &App) {
    let title = format!("{}· ! or Esc closes ", health_title(&app.fleet));
    popup(f, &title, health_rows(&app.fleet), 120);
}

fn render_help(f: &mut Frame) {
    let row = |k: &str, what: &str| Line::from(vec![Span::styled(format!(" {k:<14}"), Style::default().fg(Color::Cyan)), Span::raw(what.to_string())]);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, what)| row(k, what))
        .chain([Line::from(""), Line::from(Span::styled(" per pane  (a: an admiral on it — to rule on its escalation, else to investigate)", Style::default().add_modifier(Modifier::BOLD)))])
        .chain(PANE_KEYS.iter().map(|(pane, keys)| row(pane, keys)))
        .collect();
    popup(f, " keys · ? or Esc closes ", lines, 104);
}

/// The dashboard's last reply (`App::notify`), boxed at the body's bottom right for a few seconds:
/// cyan, or red with a `✗` on a failure. Clipped to the body's width.
fn render_notice(f: &mut Frame, area: Rect, app: &App) {
    let Some((said, _)) = app.notice.as_ref().filter(|(_, at)| at.elapsed().as_secs() < NOTICE_SECS) else {
        return;
    };
    let (text, style) = match said {
        Ok(s) => (Line::from(format!(" {s} ")), Style::default().fg(Color::Cyan)),
        Err(s) => (Line::from(format!(" ✗ {s} ")), Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
    };
    // One cell in from the corner, inside the last pane's border.
    let (w, h) = ((text.width() as u16 + 2).min(area.width.saturating_sub(2)), 3.min(area.height.saturating_sub(2)));
    let rect = Rect::new(area.right().saturating_sub(w + 1), area.bottom().saturating_sub(h + 1), w, h);
    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(text).style(style).block(Block::default().borders(Borders::ALL).border_style(style)), rect);
}

fn render_tab_strip(f: &mut Frame, area: Rect, app: &App) {
    let titles: Vec<Line> = TabId::all().iter().map(|t| Line::from(t.label())).collect();
    let selected = TabId::all().iter().position(|t| *t == app.tab).unwrap_or(0);
    // fleetd's mode, as its last reconcile pass ran it: red while it only plans, green while live.
    let mode = match app.fleet.tick.as_ref().and_then(|t| t.payload["dry_run"].as_bool()) {
        Some(true) => Span::styled("dry_run=true", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        Some(false) => Span::styled("dry_run=false", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        None => Span::styled("dry_run=?", Style::default().fg(Color::DarkGray)),
    };
    // fleetd's last health check: green passing, yellow passing with a warning, red failing (`!` says why).
    let health = Span::styled(
        match health(&app.fleet.health) {
            None => "health=?",
            Some(Ok(())) => "health=true",
            Some(Err(_)) => "health=false",
        },
        health_color(&app.fleet.health).add_modifier(Modifier::BOLD),
    );
    let title = Line::from(vec![Span::raw(" fleet: "), mode, Span::raw(" · "), health, Span::raw(" ")]);
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title(title))
        .select(selected)
        .highlight_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
    f.render_widget(tabs, area);
}

/// The active tab's panes, stacked top to bottom (zoom shows just the focused one).
fn render_body(f: &mut Frame, area: Rect, app: &App) {
    let panes: Vec<Pane> = if app.zoomed { vec![app.pane()] } else { app.tab.panes().iter().map(|&s| app.shown(s)).collect() };
    // Every pane gets an equal share of the tab's height.
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(panes.iter().map(|_| Constraint::Fill(1)))
        .split(area);
    for (pane, area) in panes.into_iter().zip(areas.iter()) {
        let (title, header, rows) = pane_view(app, pane);
        let focused = pane == app.pane();
        draw_pane(f, *area, &title, focused, header, rows, app.cursor(pane));
    }
}


/// The focused pane as text — its title, header and every row, not just those in view.
pub fn pane_text(app: &App) -> (usize, String) {
    let (title, header, rows) = pane_view(app, app.pane());
    let text = |l: Line| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
    plain(std::iter::once(title.trim().to_string()).chain(header.into_iter().chain(rows).map(text)))
}

/// Lines as plain text: each trimmed at the end, trailing blank lines dropped; with the line count.
pub fn plain(lines: impl Iterator<Item = String>) -> (usize, String) {
    let mut lines: Vec<String> = lines.map(|l| l.trim_end().to_string()).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    (lines.len(), lines.join("\n") + "\n")
}

/// A peek at the panes hidden in this one's slot (`h`/`l` turn to them), in turn from it: each
/// name and count, so you see whether one holds anything before you turn. Empty for a pane alone.
fn peek(app: &App, pane: Pane) -> String {
    let ring = app.tab.panes().iter().map(|s| s.ring()).find(|r| r.contains(&pane)).unwrap_or(&[]);
    let at = ring.iter().position(|p| *p == pane).unwrap_or(0);
    let hidden: Vec<String> = (1..ring.len()).map(|i| ring[(at + i) % ring.len()]).map(|p| format!("{} ({})", p.peek_label(), app.count(p))).collect();
    if hidden.is_empty() { String::new() } else { format!("/ {} ", hidden.join(" · ")) }
}

/// A pane's title, column header (if any), and rows.
fn pane_view(app: &App, pane: Pane) -> (String, Option<Line<'static>>, Vec<Line<'static>>) {
    let f = &app.fleet;
    match pane {
        Pane::Dispatched | Pane::HandOrders => (
            if pane == Pane::Dispatched {
                format!(" Dispatch · {} worker orders {}", app.count(pane), peek(app, pane))
            } else {
                format!(" Dispatch · {} hand orders {}", app.count(pane), peek(app, pane))
            },
            Some(header(&[
                ("Ticket", 12),
                ("Convoy", 7),
                ("Crew", 7),
                ("Phase", 15),
                ("Status", 12),
                ("Age", 6),
                ("Waiting on", 0),
            ])),
            app.orders(pane)
                .into_iter()
                .map(|o| {
                    let t = Some(&o.order.ticket);
                    order_row(o, ticket_convoy_cell(f.convoy_of(t), f.on_path(t)))
                })
                .collect(),
        ),
        Pane::Impl | Pane::Hands => (
            if pane == Pane::Impl {
                format!(" Workers · {} {}", app.count(pane), peek(app, pane))
            } else {
                format!(" Hands · {} {}", app.count(pane), peek(app, pane))
            },
            Some(header(&[
                ("Ticket", 12),
                ("Convoy", 7),
                ("Crew", 7),
                ("State", 13),
                ("Live", 7),
                ("MR", 7),
                ("Pipeline", 9),
                ("Age", 0),
            ])),
            (if pane == Pane::Impl { &f.workers } else { &f.hands })
                .iter()
                .map(|c| {
                    let t = c.session.ticket.as_ref();
                    let moored = t.is_some_and(|t| f.moored.contains(&t.0));
                    builder_row(c, f.is_up(c), f.ship_of(t), ticket_convoy_cell(f.convoy_of(t), f.on_path(t)), moored)
                })
                .collect(),
        ),
        Pane::Merge => (
            format!(" Merge · {} landing ", app.count(pane)),
            Some(header(&[
                ("Ticket", 12),
                ("Convoy", 7),
                ("Sailor", 15),
                ("Live", 7),
                ("MR", 7),
                ("Pipeline", 9),
                ("Appr", 5),
                ("Armed", 6),
                ("Thr", 6),
                ("Blocked on", 14),
                ("Age", 6),
                ("Merge status", 0),
            ])),
            f.landing
                .iter()
                .map(|r| {
                    let t = r.ship.ticket.as_ref();
                    let held = t.is_some_and(|t| f.held_reasons.contains_key(&t.0));
                    let moored = t.is_some_and(|t| f.moored.contains(&t.0));
                    landing_row(r, r.sailor.as_ref().is_some_and(|s| f.is_up(s)), ticket_convoy_cell(f.convoy_of(t), f.on_path(t)), held, moored)
                })
                .collect(),
        ),
        Pane::Reviews => (
            format!(" Reviews · {} on watch ", app.count(pane)),
            Some(header(&[("MR", 7), ("On", 11), ("Pilot", 14), ("Lookout", 10), ("Live", 7), ("Age", 6), ("Title", 0)])),
            f.lookouts().map(|c| review_row(c, f.is_up(c), f.ship_on(c))).collect(),
        ),
        Pane::Convoys => (
            format!(" Convoys · {} open ", app.count(pane)),
            Some(header(&[("Convoy", 16), ("Captain", 10), ("Live", 7), ("Launched", 9), ("Open", 6), ("Path", 6), ("Ref/Conf", 9), ("Title", 0)])),
            f.convoys.iter().map(|c| convoy_row(c, f)).collect(),
        ),
        Pane::Charts => (
            format!(" Charts · {} convoys · {} boatswains ", f.charted_convoys().count(), f.boatswains.len()),
            Some(header(&[("Convoy", 20), ("Chart", 10), ("Live", 7), ("Report", 7), ("Charted", 9), ("Path", 6), ("Held", 5), ("Prop", 5), ("Title", 0)])),
            f.chart().into_iter().map(|row| match row {
                Charted::Chart(c) => chart_row(c, f),
                Charted::Boatswain { cog, branch } => boatswain_row(cog, branch, f),
            }).collect(),
        ),
        Pane::Proposals => (
            format!(" Proposals · {} open {}", app.count(pane), peek(app, pane)),
            Some(header(&[("Id", 5), ("Ticket", 12), ("From", 12), ("Convoy", 16), ("Age", 6), ("Detail", 0)])),
            f.proposals.iter().map(|p| proposal_row(p, f.convoy_no(p.proposed.convoy()))).collect(),
        ),
        Pane::Held => (
            format!(" Held · {} tickets {}", app.count(pane), peek(app, pane)),
            Some(header(&[("Ticket", 12), ("Convoy", 16), ("Path", 5), ("Next", 13), ("Why held", 0)])),
            f.held.iter().map(|t| held_row(t, f)).collect(),
        ),
        Pane::Log => (
            format!(
                " fleetd · {} · {} · newest first ",
                if f.fleetd_up { "up" } else { "down" },
                app.project.log().strip_prefix(&app.project.root).unwrap_or(&app.project.log()).display()
            ),
            None,
            f.log.iter().map(|l| log_row(l)).collect(),
        ),
    }
}

fn render_footer(f: &mut Frame, area: Rect, app: &App) {
    let dim = Style::default().fg(Color::DarkGray);
    let zoom = format!(
        "{}{}{}",
        if app.zoomed { "[ZOOMED]  " } else { "" },
        if app.critical_only { "[CRITICAL PATH]  " } else { "" },
        if app.under_way_only { "[UNDER WAY]  " } else { "" }
    );
    let status = match &app.fleet.load_error {
        Some(e) => format!("ledger unreachable: {}", short(e, 48)),
        None => tick_summary(&app.fleet.tick),
    };
    let status = if app.fleet.fleetd_up { status } else { format!("fleetd down (see Log) · {status}") };
    f.render_widget(Paragraph::new(Span::styled(format!(" {zoom}{status}  ·  ? keys"), dim)), area);
}

/// fleetd's last health check: passed, or missed (why); `None` before the first one.
pub(crate) fn health(check: &Option<Event>) -> Option<Result<(), String>> {
    let p = &check.as_ref()?.payload;
    if p.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Some(Ok(()));
    }
    let problems: Vec<&str> = p.get("problems").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()).collect();
    Some(Err(problems.join("; ")))
}

// ── the line, by phase ───────────────────────────────────────────────────────────

fn order_row(o: &OrderRow, convoy: (String, usize, Style)) -> Line<'static> {
    let crew = if o.order.auto_impl { "worker" } else { "hand" };
    let status = o.status.map(|s| s.as_str().to_string()).unwrap_or_else(|| "—".into());
    let mut waiting = Vec::new();
    if !o.blockers.is_empty() {
        waiting.push(format!("⛔ {}", o.blockers.join(", ")));
    }
    if let Some(reason) = &o.held {
        waiting.push(format!("⚓ {reason}")); // last: the screen clips it, a yank keeps it whole
    }
    let waiting = if waiting.is_empty() { "—".to_string() } else { waiting.join("  ") };
    let waiting_style = if waiting == "—" { dim() } else { Style::default().fg(Color::Yellow) };
    let phase_style = match o.phase {
        Phase::Waiting => yellow(),
        Phase::Implementation => Style::default(),
        Phase::Merge => Style::default().fg(Color::Cyan),
    };
    cells(vec![
        (o.order.ticket.0.clone(), 12, Style::default()),
        convoy,
        (crew.into(), 7, Style::default()),
        (o.phase.as_str().into(), 15, phase_style),
        (status, 12, Style::default()),
        (fmt_age(o.age_secs), 6, dim()),
        (waiting, 0, waiting_style),
    ])
}

fn builder_row(c: &CogRow, up: bool, ship: Option<&ShipRow>, convoy: (String, usize, Style), moored: bool) -> Line<'static> {
    let s = &c.session;
    let state = c.state.clone().unwrap_or_else(|| "·".into());
    // An anchored builder shows ⚓ before its state, as an anchored ship does.
    let (state, state_style) = match s.anchored_at {
        Some(_) => (format!("⚓ {state}"), state_style("anchored")),
        None => (state.clone(), state_style(&state)),
    };
    let (mr, pipe) = match ship {
        Some(r) => (format!("!{}", r.ship.iid), pipeline(r.snapshot.as_ref())),
        None => ("—".into(), ("—".into(), dim())),
    };
    cells(vec![
        ticket_cell(s.ticket.as_ref(), ship.and_then(|r| r.snapshot.as_ref()), moored),
        convoy,
        (s.kind.as_str().into(), 7, Style::default()),
        (state, 13, state_style),
        live_cell(c.liveness.as_deref(), up),
        (mr, 7, Style::default()),
        (pipe.0, 9, pipe.1),
        (fmt_age(c.age_secs), 0, dim()),
    ])
}

fn landing_row(r: &LandingRow, up: bool, convoy: (String, usize, Style), held: bool, moored: bool) -> Line<'static> {
    let snap = r.snapshot.as_ref();
    // An ended sailor's last word stays visible, dimmed: the ship is at rest. An anchored ticket
    // shows ⚓ before it, whatever its sailor last said: no sailor sweeps it until it's weighed.
    let sailor = crate::source::sailor_label(r.sailor.as_ref());
    let sailor_style = if held { state_style("anchored") } else if r.live { state_style(&sailor) } else { dim() };
    let sailor = if held { format!("⚓ {sailor}") } else { sailor };
    let age = r.sailor.as_ref().and_then(|s| s.age_secs);
    let live = if r.live { live_cell(r.sailor.as_ref().and_then(|s| s.liveness.as_deref()), up) } else { ("off".into(), 7, dim()) };
    let pipe = pipeline(snap);
    let (appr, appr_style) = match snap {
        Some(s) => {
            let ok = s.approvals.current >= s.approvals.required;
            (format!("{}/{}", s.approvals.current, s.approvals.required), if ok { green() } else { yellow() })
        }
        None => ("—".into(), dim()),
    };
    let (armed, armed_style) = match snap {
        Some(s) if s.on_merge_train => ("train".into(), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Some(s) if s.armed => ("armed".into(), green()),
        _ => ("—".into(), dim()),
    };
    let (threads, threads_style) = match snap {
        Some(s) => (format!("{}/{}", s.open_threads, s.total_threads), if s.open_threads > 0 { yellow() } else { green() }),
        None => ("—".into(), dim()),
    };
    let (blocked, blocked_style) =
        if r.blocked_on.is_empty() { ("—".into(), dim()) } else { (r.blocked_on.join(","), yellow()) };
    let merge_status = match snap {
        Some(s) if s.has_conflicts => "conflict".to_string(),
        Some(s) => s.merge_status.clone().unwrap_or_else(|| "—".into()),
        None => "—".into(),
    };
    let merge_style = if merge_status == "conflict" { red() } else { Style::default() };
    cells(vec![
        ticket_cell(r.ship.ticket.as_ref(), snap, moored),
        convoy,
        (sailor, 15, sailor_style),
        live,
        (format!("!{}", r.ship.iid), 7, Style::default()),
        (pipe.0, 9, pipe.1),
        (appr, 5, appr_style),
        (armed, 6, armed_style),
        (threads, 6, threads_style),
        (blocked, 14, blocked_style),
        (fmt_age(age), 6, dim()),
        (merge_status, 0, merge_style),
    ])
}

/// A lookout on watch over an MR: the MR, what it's on (our ticket, or `ally`), its author, the
/// lookout's last report (`·` none yet), and the MR's title.
fn review_row(c: &CogRow, up: bool, ship: Option<&ShipRow>) -> Line<'static> {
    let state = c.state.clone().unwrap_or_else(|| "·".into());
    let title = ship.and_then(|r| r.snapshot.as_ref()).map(|s| s.title.clone()).unwrap_or_else(|| "—".into());
    let on = match ship {
        Some(r) if r.ours => r.ship.ticket.as_ref().map_or_else(|| "ours".into(), |t| t.0.clone()),
        Some(_) => "ally".into(),
        None => "—".into(),
    };
    cells(vec![
        (ship.map_or_else(|| "—".into(), |r| format!("!{}", r.ship.iid)), 7, Style::default()),
        (on, 11, Style::default()),
        (ship.map_or_else(|| "—".into(), |r| r.ship.pilot.clone()), 14, Style::default()),
        (state.clone(), 10, state_style(&state)),
        live_cell(c.liveness.as_deref(), up),
        (fmt_age(c.age_secs), 6, dim()),
        (title, 0, Style::default()),
    ])
}

/// An open convoy: its captain (the cog that dispatches it) while one is live — `enter` switches
/// to it — and how many of its tickets are still open (not done / cancelled).
fn convoy_row(c: &Convoy, f: &crate::source::Fleet) -> Line<'static> {
    let members: Vec<&Ticket> = f.board.iter().filter(|t| t.convoy.as_ref() == Some(&c.key)).collect();
    let is_open = |t: &Ticket| !matches!(t.status, Some(domain::TicketStatus::Done) | Some(domain::TicketStatus::Cancelled));
    let open = members.iter().filter(|t| is_open(t)).count();
    let path = f.path_of(&c.key);
    let cog = |row: Option<&CogRow>| match row {
        Some(r) => {
            let state = r.state.clone().unwrap_or_else(|| "·".into());
            let style = state_style(&state);
            ((state, 10, style), live_cell(r.liveness.as_deref(), f.is_up(r)))
        }
        None => (("—".into(), 10, dim()), ("off".into(), 7, dim())),
    };
    let launched = |at: &std::collections::HashMap<String, String>| (fmt_age(at.get(&c.key.0).and_then(|at| age_of(at))), 9, dim());
    let (captain, captain_live) = cog(f.captain_of(&c.key));
    let anchor = if c.anchored_at.is_some() { "⚓ " } else { "" };
    cells(vec![
        convoy_cell(Some(c.no).filter(|n| *n > 0), Some(&c.key.0), 16),
        captain,
        captain_live,
        launched(&f.captain_launched),
        (format!("{open}/{}", members.len()), 6, Style::default()),
        match c.goal {
            Some(_) => (format!("{}/{}", path.iter().filter(|t| is_open(t)).count(), path.len()), 6, Style::default()),
            None => ("—".into(), 6, dim()),
        },
        match f.verdicts.get(&c.key.0) {
            Some((refuted, confirmed)) => (format!("{refuted}/{confirmed}"), 9, Style::default()),
            None => ("—".into(), 9, dim()),
        },
        (format!("{anchor}{}", c.title.as_deref().unwrap_or("")), 0, Style::default()),
    ])
}

/// Charts · a convoy with a goal: whether its captain charts it next (`due`: it moved since its last
/// chart) or it stands `charted`, the captain's liveness and report, when it was last charted, and its
/// critical path (`open/total`), how many path tickets are held, and the proposals naming it.
fn chart_row(c: &Convoy, f: &crate::source::Fleet) -> Line<'static> {
    let is_open = |t: &&&Ticket| !matches!(t.status, Some(domain::TicketStatus::Done) | Some(domain::TicketStatus::Cancelled));
    let path = f.path_of(&c.key);
    let (last, moved) = f.charted.get(&c.key.0).cloned().unwrap_or((None, true));
    let state = if moved { ("due".to_string(), 10, yellow()) } else { ("charted".to_string(), 10, green()) };
    let (live, report) = match f.captain_of(&c.key) {
        Some(r) => (live_cell(r.liveness.as_deref(), f.is_up(r)), (fmt_age(r.age_secs), 7, dim())),
        None => (("off".into(), 7, dim()), ("—".into(), 7, dim())),
    };
    let proposals = f.proposals.iter().filter(|p| p.proposed.convoy() == Some(&c.key)).count();
    cells(vec![
        convoy_cell(Some(c.no).filter(|n| *n > 0), Some(&c.key.0), 20),
        state,
        live,
        report,
        (fmt_age(last.as_deref().and_then(age_of)), 9, dim()),
        match c.goal {
            Some(_) => (format!("{}/{}", path.iter().filter(is_open).count(), path.len()), 6, Style::default()),
            None => ("—".into(), 6, dim()),
        },
        (path.iter().filter(|t| t.held).count().to_string(), 5, Style::default()),
        (proposals.to_string(), 5, Style::default()),
        (c.title.clone().unwrap_or_default(), 0, Style::default()),
    ])
}

/// A convoy's own color, by its number: the same on every pane and every refresh, distinct for the
/// first twelve, and clear of the status colors (green, yellow, red, cyan). No number: dimmed.
fn convoy_style(no: Option<i64>) -> Style {
    // 256-color: sky, peach, violet, seafoam, pink, steel, lavender, mauve, tan, teal, rose, slate
    const HUES: [u8; 12] = [75, 216, 141, 115, 213, 67, 147, 139, 180, 73, 174, 103];
    match no {
        Some(n) if n > 0 => Style::default().fg(Color::Indexed(HUES[(n as usize - 1) % HUES.len()])),
        _ => dim(),
    }
}

/// A ticket's key, `🚧` beside it when its MR is a draft, `🪢` when it's moored (its MR never
/// armed), `📝` when a reviewer requested changes on its MR.
fn ticket_cell(ticket: Option<&domain::TicketKey>, snap: Option<&ShipSnapshot>, moored: bool) -> (String, usize, Style) {
    let mut key = ticket.map_or_else(|| "—".into(), |t| t.0.clone());
    if snap.is_some_and(|s| s.state == domain::ShipState::Draft) {
        key += " 🚧";
    }
    if moored {
        key += " 🪢";
    }
    if snap.is_some_and(|s| s.merge_status.as_deref() == Some("requested_changes")) {
        key += " 📝";
    }
    (key, 12, Style::default())
}

/// A ticket's convoy cell (`#N`), starred when the ticket is on its convoy's critical path.
fn ticket_convoy_cell(no: Option<i64>, critical: bool) -> (String, usize, Style) {
    let (text, width, style) = convoy_cell(no, None, 7);
    (if critical { format!("{text}*") } else { text }, width, style)
}

/// A convoy cell, in its convoy's color: `#N`, then its key when given; the bare key (or `—`) for
/// a convoy that isn't open.
fn convoy_cell(no: Option<i64>, key: Option<&str>, width: usize) -> (String, usize, Style) {
    let text = match (no, key) {
        (Some(n), Some(k)) => format!("#{n} {k}"),
        (Some(n), None) => format!("#{n}"),
        (None, Some(k)) => k.to_string(),
        (None, None) => "—".into(),
    };
    (text, width, convoy_style(no))
}

/// Proposals · a proposal: accept or drop it. A draft held before proposals were filed on propose
/// has no ticket yet.
fn proposal_row(p: &Proposal, convoy_no: Option<i64>) -> Line<'static> {
    let key = |k: Option<&String>| k.cloned().unwrap_or_else(|| "—".into());
    let (ticket, detail) = match &p.proposed {
        Proposed::New(d) => ("—".to_string(), format!("{}: {}", d.kind, d.title)),
        Proposed::Existing { ticket, why, .. } => (ticket.0.clone(), why.clone()),
    };
    cells(vec![
        (format!("#{}", p.id.0), 5, Style::default()),
        (ticket, 12, Style::default()),
        (key(p.from_ticket.as_ref().map(|k| &k.0)), 12, Style::default()),
        convoy_cell(convoy_no, p.proposed.convoy().map(|c| c.0.as_str()), 16),
        (fmt_age(age_of(&p.created_at)), 6, dim()),
        (detail, 0, Style::default()),
    ])
}

/// Held · a convoy ticket held off the line, and who moves it next: its boatswain (`grooming`), the
/// queue reconcile seats boatswains from (`queued #n`), or the operator (`yours`: past its groom
/// rounds, or held for another reason).
fn held_row(t: &Ticket, f: &crate::source::Fleet) -> Line<'static> {
    let queued = f.groom_queue.iter().position(|(k, _)| k == &t.key);
    let (next, style) = match (f.boatswain_on(&t.key), queued) {
        (Some(_), _) => ("grooming".to_string(), green()),
        (None, Some(i)) => (format!("queued #{}", i + 1), yellow()),
        (None, None) => ("yours".to_string(), Style::default().fg(Color::Red)),
    };
    let reason = f.held_reasons.get(&t.key.0).map(String::as_str).filter(|r| !r.is_empty()).unwrap_or("(no reason given)");
    cells(vec![
        (t.key.0.clone(), 12, Style::default()),
        convoy_cell(f.convoy_no(t.convoy.as_ref()), t.convoy.as_ref().map(|c| c.0.as_str()), 16),
        path_cell(f, Some(&t.key)),
        (next, 13, style),
        (format!("⚓ {reason}"), 0, dim()),
    ])
}

// ── boatswains ─────────────────────────────────────────────────────────────────────

fn path_cell(f: &crate::source::Fleet, ticket: Option<&domain::TicketKey>) -> (String, usize, Style) {
    if f.on_path(ticket) { ("●".into(), 5, Style::default().fg(Color::Red)) } else { ("".into(), 5, dim()) }
}

fn why_held(f: &crate::source::Fleet, ticket: Option<&domain::TicketKey>) -> (String, usize, Style) {
    let why = ticket.and_then(|t| f.held_reasons.get(&t.0)).filter(|r| !r.is_empty()).cloned().unwrap_or_else(|| "—".into());
    (why, 0, dim())
}

/// Charts · a boatswain, under its convoy's chart (`├─ 2.1 ARMT-7`), or on its own row when its
/// ticket's convoy has no goal to chart (`ARMT-7 · #4`, or `ARMT-7` outside every open convoy).
fn boatswain_row(c: &CogRow, branch: Option<Branch>, f: &crate::source::Fleet) -> Line<'static> {
    let ticket = c.session.ticket.as_ref();
    let key = ticket.map(|t| t.0.clone()).unwrap_or_default();
    let no = f.convoy_of(ticket);
    let first = match branch {
        Some(b) => format!("{} {}.{} {key}", if b.last { "└─" } else { "├─" }, b.convoy, b.nth),
        None => no.map_or(key.clone(), |n| format!("{key} · #{n}")),
    };
    let (state, w, style) = state_cell(c.state.as_deref());
    cells(vec![
        (first, 20, convoy_style(no)),
        (state, w - 1, style),
        live_cell(c.liveness.as_deref(), f.is_up(c)),
        (fmt_age(c.age_secs), 7, dim()),
        (fmt_age(age_of(&c.session.created_at)), 9, dim()),
        (if f.on_path(ticket) { "●".into() } else { String::new() }, 6, Style::default().fg(Color::Red)),
        (String::new(), 5, dim()),
        (String::new(), 5, dim()),
        why_held(f, ticket),
    ])
}

// ── health ─────────────────────────────────────────────────────────────────────────

/// The health check's color: green while the last one passed, yellow with a warning, red on a failure
/// (the footer says why), dim before the first.
fn health_color(check: &Option<Event>) -> Style {
    let warned = || check.as_ref().is_some_and(|e| checks_of(e).iter().any(|c| c.status == HealthStatus::Warn));
    match health(check) {
        None => dim(),
        Some(Err(_)) => Style::default().fg(Color::Red),
        Some(Ok(())) if warned() => yellow(),
        Some(Ok(())) => green(),
    }
}

/// The named checks a health event recorded; none from one recorded before they were named.
fn checks_of(e: &Event) -> Vec<HealthCheck> {
    serde_json::from_value(e.payload["checks"].clone()).unwrap_or_default()
}

fn health_title(f: &crate::source::Fleet) -> String {
    let checks = f.health.as_ref().map(checks_of).unwrap_or_default();
    let count = |s| checks.iter().filter(|c| c.status == s).count();
    let state = match (count(HealthStatus::Fail), count(HealthStatus::Warn)) {
        (0, 0) if checks.is_empty() => "no named checks yet".to_string(),
        (0, 0) => "✓ passing".to_string(),
        (0, w) => format!("! {w} warning"),
        (n, _) => format!("✗ {n} failing — lookouts held"),
    };
    // It runs right after each sync, and records only a change: the later of the two is when it last ran.
    let ran = [f.last_sync.as_deref(), f.health.as_ref().map(|e| e.created_at.as_str())].into_iter().flatten().filter_map(age_of).min();
    format!(" Health · {state} · checked {} ago ", fmt_age(ran))
}

/// The health popup: each group in a line when all its checks are ok, else its checks that aren't
/// (! warn, ✗ fail, – unset), what each checks (faded), why and its fix; then the last few changes,
/// newest first.
pub(crate) fn health_rows(f: &crate::source::Fleet) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut rows = Vec::new();
    let checks = f.health.as_ref().map(checks_of).unwrap_or_default();
    if checks.is_empty() {
        rows.push(Line::styled("No named checks recorded yet: fleetd records them on its next check.", dim()));
    }
    let mut groups: Vec<(String, Vec<&HealthCheck>)> = Vec::new();
    for c in &checks {
        match groups.last_mut() {
            Some((g, members)) if *g == c.group => members.push(c),
            _ => groups.push((c.group.clone(), vec![c])),
        }
    }
    for (group, members) in groups {
        let ok = members.iter().filter(|c| c.status == HealthStatus::Ok).count();
        let mut line = vec![Span::styled(format!("{group:<18}"), bold)];
        if ok > 0 {
            line.push(Span::styled(format!("✓ {ok}"), green()));
        }
        rows.push(Line::from(line));
        for c in members.into_iter().filter(|c| c.status != HealthStatus::Ok) {
            let (mark, style) = match c.status {
                HealthStatus::Warn => ("!", yellow()),
                HealthStatus::Fail => ("✗", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                _ => ("–", dim()),
            };
            rows.push(Line::from(vec![Span::raw("  "), Span::styled(format!("{mark} {:<16}", c.name), style), Span::styled(c.about.clone(), dim())]));
            if let Some(detail) = &c.detail {
                rows.push(Line::from(vec![Span::raw("      "), Span::styled(format!("↳ {detail}"), style.remove_modifier(Modifier::BOLD))]));
            }
        }
    }
    rows.push(Line::from(""));
    rows.push(Line::styled("Changes", bold));
    // Each fleetd boot records health afresh: only a change of state is a change, at its first record.
    let mut changes: Vec<(&Event, (&'static str, String, Style))> = Vec::new();
    for e in f.health_history.iter().rev() {
        let state = health_state(e);
        if changes.last().is_none_or(|(_, last)| last.1 != state.1) {
            changes.push((e, state));
        }
    }
    for (e, (mark, text, style)) in changes.into_iter().rev().take(HEALTH_CHANGES) {
        rows.push(Line::from(vec![
            Span::styled(format!("  {:<8}", fmt_age(age_of(&e.created_at))), dim()),
            Span::styled(format!("{mark} {text}"), style),
        ]));
    }
    rows
}

/// How many of the health check's changes the popup shows.
const HEALTH_CHANGES: usize = 5;

/// A recorded health check, in a word: passing, warning on some checks, or failing on some.
fn health_state(e: &Event) -> (&'static str, String, Style) {
    let checks = checks_of(e);
    let named = |s| checks.iter().filter(|c| c.status == s).map(|c| c.name.clone()).collect::<Vec<_>>().join(", ");
    if e.payload["ok"].as_bool().unwrap_or(false) {
        return match named(HealthStatus::Warn) {
            w if w.is_empty() => ("✓", "passing".to_string(), green()),
            w => ("!", format!("passing, warning: {w}"), yellow()),
        };
    }
    let failing = match named(HealthStatus::Fail) {
        n if n.is_empty() => e.payload["problems"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).collect::<Vec<_>>().join("; "),
        n => n,
    };
    ("✗", format!("failing: {failing}"), Style::default().fg(Color::Red))
}

/// A fleetd log line (`<date> <time> <LEVEL> <module>: <message>`): the time, the level coloured,
/// the rest as written. A line not in that shape (a panic's trailer) shows as is.
fn log_row(line: &str) -> Line<'static> {
    let plain = || Line::from(line.to_string());
    let mut words = line.split_whitespace();
    let (Some(_date), Some(time), Some(level)) = (words.next(), words.next(), words.next()) else { return plain() };
    let (level_style, msg_style) = match level {
        "ERROR" => (Style::default().fg(Color::Red).add_modifier(Modifier::BOLD), Style::default().fg(Color::Red)),
        "WARN" => (yellow(), yellow()),
        "INFO" => (Style::default(), Style::default()),
        _ => return plain(),
    };
    let msg = line.split_once(level).map(|(_, m)| m.trim_start()).unwrap_or("");
    Line::from(vec![
        Span::styled(format!("{time} "), dim()),
        Span::styled(format!("{level:<5} "), level_style),
        Span::styled(msg.to_string(), msg_style),
    ])
}

/// A one-line summary of fleetd's last reconcile tick, for the footer.
fn tick_summary(tick: &Option<Event>) -> String {
    let Some(e) = tick else { return "no tick yet".into() };
    let p = &e.payload;
    let age = fmt_age(age_of(&e.created_at));
    if p.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false) {
        let n = p.get("planned").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        format!("tick: {} planned (dry-run) · {}", n, age)
    } else {
        let applied = p.get("applied").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        let failed = p.get("failed").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        format!("tick: {} applied, {} failed · {}", applied, failed, age)
    }
}

// ── shared helpers ───────────────────────────────────────────────────────────────

/// Draw a bordered pane: an optional column header, then the rows, the cursor row
/// highlighted when focused.
fn draw_pane(
    f: &mut Frame,
    area: Rect,
    title: &str,
    focused: bool,
    header: Option<Line<'static>>,
    rows: Vec<Line<'static>>,
    cursor: usize,
) {
    let block = Block::default().borders(Borders::ALL).title(title.to_string()).border_style(border_style(focused));
    let highlight = Style::default().fg(Color::Black).bg(Color::Cyan);
    // Scroll just enough that the cursor row stays inside the border (and under the header).
    let visible = (area.height.saturating_sub(2) as usize).saturating_sub(header.is_some() as usize).max(1);
    let offset = (cursor + 1).saturating_sub(visible);
    let rows = rows
        .into_iter()
        .enumerate()
        .skip(offset)
        .map(|(i, line)| if focused && i == cursor { line.patch_style(highlight) } else { line });
    let lines: Vec<Line> = header.into_iter().chain(rows).collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// A row of fixed-width cells; width `0` = the last, free-running column.
fn cells(cols: Vec<(String, usize, Style)>) -> Line<'static> {
    let spans: Vec<Span> = cols
        .into_iter()
        .map(|(text, width, style)| match width {
            0 => Span::styled(text, style),
            // Padded by display width, so a wide glyph (⚓, 📝) keeps the columns aligned.
            w => {
                let text = short(&text, w);
                let pad = w.saturating_sub(Span::raw(text.as_str()).width());
                Span::styled(format!("{text}{:pad$} ", ""), style)
            }
        })
        .collect();
    Line::from(spans)
}

fn state_cell(state: Option<&str>) -> (String, usize, Style) {
    match state {
        Some(a) => (a.to_string(), 11, state_style(a)),
        None => ("—".into(), 11, dim()),
    }
}

fn header(cols: &[(&str, usize)]) -> Line<'static> {
    let style = Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD);
    cells(cols.iter().map(|(name, w)| (name.to_string(), *w, style)).collect())
}

/// The liveness cell: fleetd's read of the cog's tmux (active / quiet / idle / dead) — or, with
/// fleetd unreachable, the dashboard's own probe (`up` / `dead`). `enter` lands only on a live one.
fn live_cell(liveness: Option<&str>, up: bool) -> (String, usize, Style) {
    let live = match liveness {
        Some(l) => l.to_lowercase(),
        None if up => "up".into(),
        None => "dead".into(),
    };
    let style = match live.as_str() {
        "active" | "up" => green(),
        "quiet" => yellow(),
        "idle" => Style::default(),
        "dead" => Style::default().fg(Color::Red),
        _ => dim(),
    };
    (live, 7, style)
}

fn pipeline(snap: Option<&ShipSnapshot>) -> (String, Style) {
    match snap.and_then(|s| s.pipeline) {
        Some(PipelineStatus::Success) => ("success".into(), green()),
        Some(PipelineStatus::Failed) => ("failed".into(), Style::default().fg(Color::Red)),
        Some(PipelineStatus::Running) => ("running".into(), yellow()),
        Some(p) => (format!("{:?}", p).to_lowercase(), dim()),
        None => ("—".into(), dim()),
    }
}

/// A cog's state, one vocabulary for every cog: green at work, dim at rest, red when it needs you,
/// magenta when you hold it.
fn state_style(state: &str) -> Style {
    match state {
        "escalated" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        "flagged" | "recommended" => yellow().add_modifier(Modifier::BOLD),
        "triage" | "ruled" => Style::default().fg(Color::Cyan),
        "trials" | "review" => Style::default().fg(Color::Blue),
        "anchored" => Style::default().fg(Color::Magenta),
        "started" | "implementing" | "sailing" | "grooming" | "concluded" | "merged" => green(),
        "sleeping" | "waiting" | "awaiting" | "unmanned" | "done" | "·" => dim(),
        _ => Style::default(),
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}
fn green() -> Style {
    Style::default().fg(Color::Green)
}
fn yellow() -> Style {
    Style::default().fg(Color::Yellow)
}
fn red() -> Style {
    Style::default().fg(Color::Red)
}

fn border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

/// Compact relative age from seconds: `12s` / `3m` / `2h04m` / `5d`. `—` when unknown.
pub(crate) fn fmt_age(secs: Option<i64>) -> String {
    let Some(secs) = secs else { return "—".into() };
    let secs = secs.max(0);
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Seconds between now and an RFC3339 timestamp (for the tick age).
fn age_of(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds())
}

/// Truncate `s` to `max` chars with an ellipsis.
fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_glyph_keeps_its_column() {
        let width = |t: &str| cells(vec![(t.into(), 12, Style::default())]).width();
        assert_eq!(width("ARMT-1 📝"), width("ARMT-1"));
        assert_eq!(width("ARMT-1 🪢 📝"), width("ARMT-1"));
        assert_eq!(width("ARMT-1 🚧"), width("ARMT-1"));
        assert_eq!(width("⚓ sleeping"), width("sleeping"));
    }
}
