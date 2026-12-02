mod action;
mod source;
mod ui;

use anyhow::Result;
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::io::stdout;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::source::Fleet;

/// A live TUI over the fleet. Reads fleetd's ledger READ-ONLY and renders the
/// line by phase, the open ships, and the sprint board — refreshing once a second.
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Cli {
    /// The fleet project to show (default: the one enclosing the cwd — the nearest fleet.toml).
    #[arg(short = 'C', value_name = "DIR")]
    dir: Option<PathBuf>,
}

/// Top-level tabs, cycled by `Tab` / `S-Tab`. Fleet (the line, top-down by phase), Log (fleetd's
/// log). The health check is a popup over any tab (`!`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TabId {
    Fleet,
    Log,
}

impl TabId {
    pub fn all() -> [TabId; 2] {
        [TabId::Fleet, TabId::Log]
    }
    pub fn label(self) -> &'static str {
        match self {
            TabId::Fleet => "Fleet",
            TabId::Log => "Log",
        }
    }
    fn step(self, delta: isize) -> Self {
        let all = Self::all();
        all[(self as isize + delta).rem_euclid(all.len() as isize) as usize]
    }
    /// The tab's panes, top to bottom — `1`..`6` focus them, `↑`/`↓` cycle them. The Fleet tab
    /// opens on the open convoys, then what waits on the operator before it can enter the line.
    pub fn panes(self) -> &'static [Pane] {
        match self {
            TabId::Fleet => &[Pane::Convoys, Pane::Navigators, Pane::Dispatched, Pane::Impl, Pane::Merge, Pane::Reviews],
            TabId::Log => &[Pane::Log],
        }
    }
}

/// Every pane on every tab. Fleet reads the line top-down: the open convoys → what waits on the
/// operator (proposals, anchored convoy tickets) → dispatched orders → builders at work (impl phase)
/// → ships being landed (merge phase) → MRs under a lookout's review, ours and allies'.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Pane {
    Dispatched,
    HandOrders,
    Impl,
    Hands,
    Merge,
    Reviews,
    Convoys,
    Navigators,
    Proposals,
    Held,
    Boatswains,
    Log,
}

impl Pane {
    const COUNT: usize = 12;
    const ALL: [Pane; Pane::COUNT] = [
        Pane::Dispatched,
        Pane::HandOrders,
        Pane::Impl,
        Pane::Hands,
        Pane::Merge,
        Pane::Reviews,
        Pane::Convoys,
        Pane::Navigators,
        Pane::Proposals,
        Pane::Held,
        Pane::Boatswains,
        Pane::Log,
    ];
    /// The coordinate the action handler keys on: `tab/pane`.
    fn coordinate(self) -> &'static str {
        match self {
            Pane::Dispatched | Pane::HandOrders => "fleet/dispatched", // one row shape: an order
            Pane::Impl | Pane::Hands | Pane::Boatswains => "fleet/impl", // one row shape: a cog on a ticket
            Pane::Merge => "fleet/merge",
            Pane::Reviews => "fleet/reviews",
            Pane::Convoys => "fleet/convoys",
            Pane::Navigators => "fleet/navigators",
            Pane::Proposals | Pane::Held => "fleet/proposals", // the row's kind tells them apart
            Pane::Log => "log/fleetd",
        }
    }
    /// The panes sharing a slot, in turn — one shows at a time, `l` / `h` turn to the next / previous.
    /// A slot is named by its first pane; a pane alone in its slot has a ring of one.
    pub fn ring(self) -> &'static [Pane] {
        match self {
            Pane::Dispatched => &[Pane::Dispatched, Pane::HandOrders, Pane::Proposals, Pane::Held],
            Pane::Impl => &[Pane::Impl, Pane::Hands],
            Pane::Navigators => &[Pane::Navigators, Pane::Boatswains],
            Pane::HandOrders => &[Pane::HandOrders],
            Pane::Hands => &[Pane::Hands],
            Pane::Proposals => &[Pane::Proposals],
            Pane::Held => &[Pane::Held],
            Pane::Boatswains => &[Pane::Boatswains],
            Pane::Merge => &[Pane::Merge],
            Pane::Reviews => &[Pane::Reviews],
            Pane::Convoys => &[Pane::Convoys],
            Pane::Log => &[Pane::Log],
        }
    }

    /// Its name in the title of a pane sharing its slot, beside its count (the peek).
    pub fn peek_label(self) -> &'static str {
        match self {
            Pane::Dispatched | Pane::Impl => "Workers",
            Pane::HandOrders | Pane::Hands => "Hands",
            Pane::Proposals => "Proposals",
            Pane::Held => "Held",
            Pane::Navigators => "Navigators",
            Pane::Boatswains => "Boatswains",
            _ => "",
        }
    }
}

/// What a yank captures: every row of the focused pane, scrolled out of view or not (`y`), or the
/// page as drawn (`Y`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum YankScope {
    Pane,
    Page,
}

pub struct App {
    pub tab: TabId,
    /// The focused pane on each tab (indexed by `TabId`).
    focus: [Pane; 2],
    /// The row cursor of each pane (indexed by `Pane`).
    cursors: [usize; Pane::COUNT],
    /// Where each slot stands in its ring (indexed by the slot's `Pane`).
    turned: [usize; Pane::COUNT],
    /// What the dashboard last said back (an action's reply, a yank's) and when: `ui` boxes it low
    /// over the body for a few seconds. Set only by `notify`.
    pub notice: Option<(action::Reply, Instant)>,
    /// The failing health check last said (its time), so `notify` says each one once.
    health_said: Option<String>,
    /// Where the action handler's replies arrive from its background thread.
    replies: (std::sync::mpsc::Sender<action::Reply>, std::sync::mpsc::Receiver<action::Reply>),
    /// The key help popup; `?` toggles it.
    pub help: bool,
    /// The health popup; `!` toggles it.
    pub health: bool,
    /// Set by `y`/`Y`; the run loop captures it on the next draw.
    pub yank_requested: Option<YankScope>,
    /// Zoom: the focused pane fills the body; `space` toggles it.
    pub zoomed: bool,
    pub critical_only: bool,
    pub under_way_only: bool,
    totals: [usize; Pane::COUNT],
    pub project: project::Project,
    pub fleet: Fleet,
    pub last_refresh: Instant,
    pub quit: bool,
}

impl App {
    fn new(project: project::Project) -> Self {
        Self {
            tab: TabId::Fleet,
            focus: TabId::all().map(|t| t.panes()[0]),
            cursors: [0; Pane::COUNT],
            turned: [0; Pane::COUNT],
            notice: None,
            health_said: None,
            replies: std::sync::mpsc::channel(),
            help: false,
            health: false,
            yank_requested: None,
            zoomed: false,
            critical_only: false,
            under_way_only: false,
            totals: [0; Pane::COUNT],
            fleet: Fleet::load(&project),
            project,
            last_refresh: Instant::now(),
            quit: false,
        }
    }

    /// The focused pane on the current tab.
    pub fn pane(&self) -> Pane {
        self.shown(self.focus[self.tab as usize])
    }

    /// The pane a tab's slot shows: the one its ring is turned to.
    pub fn shown(&self, slot: Pane) -> Pane {
        let ring = slot.ring();
        ring[self.turned[slot as usize] % ring.len()]
    }

    pub fn cursor(&self, pane: Pane) -> usize {
        self.cursors[pane as usize]
    }

    /// The orders a dispatch pane lists: the workers' (auto-implemented), or the hands' (manual), in
    /// convoy order: convoy #1's first, then #2's, …, a ticket in no open convoy last; oldest first
    /// within each.
    pub fn orders(&self, pane: Pane) -> Vec<&source::OrderRow> {
        let hands = pane == Pane::HandOrders;
        let mut orders: Vec<_> = self.fleet.dispatched.iter().filter(|o| o.order.auto_impl != hands).collect();
        orders.sort_by_key(|o| self.fleet.convoy_of(Some(&o.order.ticket)).unwrap_or(i64::MAX));
        orders
    }

    pub fn count(&self, pane: Pane) -> String {
        match (self.len(pane), self.totals[pane as usize]) {
            (n, total) if n < total => format!("{n}/{total}"),
            (n, _) => n.to_string(),
        }
    }

    pub fn len(&self, pane: Pane) -> usize {
        let f = &self.fleet;
        match pane {
            Pane::Dispatched | Pane::HandOrders => self.orders(pane).len(),
            Pane::Impl => f.workers.len(),
            Pane::Hands => f.hands.len(),
            Pane::Merge => f.landing.len(),
            Pane::Reviews => f.lookouts().count(),
            Pane::Convoys => f.convoys.len(),
            Pane::Proposals => f.proposals.len(),
            Pane::Navigators => f.navigated().count(),
            Pane::Held => f.held.len(),
            Pane::Boatswains => f.boatswains.len(),
            Pane::Log => f.log.len(),
        }
    }

    /// The focused row's `(coordinate, fields)` for the action handler — the fields are
    /// the row's action-relevant values, passed as distinct argv entries. `None` when the
    /// focused list is empty.
    ///
    /// Field schema per coordinate (the handler reads these positionally; empty = n/a):
    ///   fleet/dispatched   ticket  crew(worker|hand)
    ///   fleet/impl         ticket  kind  tmux_session  state  mr_iid
    ///   fleet/merge        ticket  mr_iid  url  sailor_tmux  sailor_state
    ///   fleet/reviews      mr_iid  url  lookout_tmux
    ///   fleet/convoys      key  title  captain_tmux  navigator_tmux
    ///   fleet/navigators   key  title  navigator_tmux
    ///   fleet/proposals    kind(proposal|anchored)  ref(proposal id | ticket key)
    fn focused_action(&self) -> Option<(String, Vec<String>)> {
        let pane = self.pane();
        let i = self.cursor(pane);
        let f = &self.fleet;
        let key = |k: Option<&domain::TicketKey>| k.map(|k| k.0.clone()).unwrap_or_default();
        let fields = match pane {
            Pane::Dispatched | Pane::HandOrders => self.orders(pane).get(i).map(|o| {
                let crew = if o.order.auto_impl { "worker" } else { "hand" };
                vec![o.order.ticket.0.clone(), crew.into()]
            }),
            Pane::Impl | Pane::Hands => (if pane == Pane::Impl { &f.workers } else { &f.hands }).get(i).map(|c| {
                let iid = f.ship_of(c.session.ticket.as_ref()).map(|s| s.ship.iid.to_string());
                vec![
                    key(c.session.ticket.as_ref()),
                    c.session.kind.as_str().into(),
                    c.session.tmux_session.clone(),
                    c.state.clone().unwrap_or_default(),
                    iid.unwrap_or_default(),
                ]
            }),
            Pane::Merge => f.landing.get(i).map(|r| {
                let tmux = r.sailor.as_ref().map(|s| s.session.tmux_session.clone());
                vec![
                    key(r.ship.ticket.as_ref()),
                    r.ship.iid.to_string(),
                    r.ship.url.clone(),
                    tmux.unwrap_or_default(),
                    r.sailor.as_ref().and_then(|s| s.state.clone()).unwrap_or_default(),
                ]
            }),
            Pane::Reviews => f.lookouts().nth(i).map(|c| {
                let ship = f.ship_on(c);
                vec![
                    ship.map(|r| r.ship.iid.to_string()).unwrap_or_default(),
                    ship.map(|r| r.ship.url.clone()).unwrap_or_default(),
                    c.session.tmux_session.clone(),
                ]
            }),
            Pane::Convoys => f.convoys.get(i).map(|c| {
                let tmux = |cog: Option<&crate::source::CogRow>| cog.map(|s| s.session.tmux_session.clone()).unwrap_or_default();
                vec![c.key.0.clone(), c.title.clone().unwrap_or_default(), tmux(f.captain_of(&c.key)), tmux(f.navigator_of(&c.key))]
            }),
            Pane::Proposals => f.proposals.get(i).map(|p| vec!["proposal".into(), p.id.0.to_string()]),
            Pane::Navigators => f.navigated().nth(i).map(|c| {
                let tmux = f.navigator_of(&c.key).map(|n| n.session.tmux_session.clone()).unwrap_or_default();
                vec![c.key.0.clone(), c.title.clone().unwrap_or_default(), tmux]
            }),
            Pane::Held => f.held.get(i).map(|t| vec!["anchored".into(), t.key.0.clone()]),
            Pane::Boatswains => f.boatswains.get(i).map(|c| {
                vec![key(c.session.ticket.as_ref()), c.session.kind.as_str().into(), c.session.tmux_session.clone(), c.state.clone().unwrap_or_default(), String::new()]
            }),
            Pane::Log => None, // no row actions; `y` yanks
        }?;
        Some((pane.coordinate().to_string(), fields))
    }

    /// Say something back to the operator: every reply and error the dashboard shows comes through
    /// here, on one line.
    fn notify(&mut self, said: action::Reply) {
        let one_line = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ");
        self.notice = Some((said.map(one_line).map_err(one_line), Instant::now()));
    }

    /// Say a newly failed health check: it holds the lookouts until it passes (`health=false` stays red).
    fn notify_health(&mut self) {
        let Some(check) = &self.fleet.health else { return };
        let Some(Err(why)) = ui::health(&self.fleet.health) else { return };
        if self.health_said.as_ref() != Some(&check.created_at) {
            self.health_said = Some(check.created_at.clone());
            self.notify(Err(format!("health: {why} · lookouts held")));
        }
    }

    fn move_active_cursor(&mut self, delta: isize) {
        let pane = self.pane();
        let n = self.len(pane);
        if n == 0 {
            return;
        }
        let c = &mut self.cursors[pane as usize];
        *c = (*c as isize + delta).clamp(0, (n - 1) as isize) as usize;
    }

    /// Focus the pane at visual position `n` (top = 0) on the current tab.
    fn focus_nth_pane(&mut self, n: usize) {
        if let Some(&p) = self.tab.panes().get(n) {
            self.focus[self.tab as usize] = p;
        }
    }

    /// Move focus to the next (`+1`) / previous (`-1`) pane on the current tab, wrapping.
    fn step_pane(&mut self, delta: isize) {
        let panes = self.tab.panes();
        let at = panes.iter().position(|p| *p == self.focus[self.tab as usize]).unwrap_or(0) as isize;
        self.focus[self.tab as usize] = panes[(at + delta).rem_euclid(panes.len() as isize) as usize];
    }

    fn handle_key(&mut self, key: crossterm::event::KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        // Ctrl-n / Ctrl-p — emacs-style aliases for ↓ / ↑ (next / previous pane). Matched before
        // the bare-keycode match below, which ignores modifiers.
        if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('n') => return self.step_pane(1),
                KeyCode::Char('p') => return self.step_pane(-1),
                _ => {}
            }
        }
        // A popup takes the next key: its own key or Esc closes it, anything else is ignored.
        if self.help {
            self.help = !matches!(key.code, KeyCode::Char('?') | KeyCode::Esc);
            return;
        }
        if self.health {
            self.health = !matches!(key.code, KeyCode::Char('!') | KeyCode::Esc);
            return;
        }
        // Reserved navigation keys — handled here, never routed to the action handler.
        match key.code {
            KeyCode::Char('?') => {
                self.help = true;
                return;
            }
            KeyCode::Char('!') => {
                self.health = true;
                return;
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.quit = true;
                return;
            }
            KeyCode::Char('r') => {
                self.refresh(true);
                return;
            }
            KeyCode::Char('y') => {
                self.yank_requested = Some(YankScope::Pane);
                return;
            }
            KeyCode::Char('Y') => {
                self.yank_requested = Some(YankScope::Page);
                return;
            }
            KeyCode::Char(' ') => {
                self.zoomed = !self.zoomed;
                return;
            }
            KeyCode::Char('c') => {
                self.critical_only = !self.critical_only;
                self.refresh(true);
                return;
            }
            KeyCode::Char('u') => {
                self.under_way_only = !self.under_way_only;
                self.refresh(true);
                return;
            }
            KeyCode::Tab => {
                self.tab = self.tab.step(1);
                return;
            }
            KeyCode::BackTab => {
                self.tab = self.tab.step(-1);
                return;
            }
            KeyCode::Up => {
                self.step_pane(-1);
                return;
            }
            KeyCode::Down => {
                self.step_pane(1);
                return;
            }
            KeyCode::Char(c @ '1'..='6') => {
                self.focus_nth_pane(c as usize - '1' as usize);
                return;
            }
            KeyCode::Char(c @ ('h' | 'l')) if self.focus[self.tab as usize].ring().len() > 1 => {
                let slot = self.focus[self.tab as usize];
                let n = slot.ring().len();
                let at = &mut self.turned[slot as usize];
                *at = if c == 'l' { (*at + 1) % n } else { (*at + n - 1) % n };
                return;
            }
            KeyCode::Char('j') => {
                self.move_active_cursor(1);
                return;
            }
            KeyCode::Char('k') => {
                self.move_active_cursor(-1);
                return;
            }
            _ => {}
        }

        // Everything else → the action handler, with the focused row's fields.
        if action::is_reserved(key.code, key.modifiers) {
            return;
        }
        let Some(key_name) = action::key_name(key.code, key.modifiers) else {
            return;
        };
        let Some((coordinate, fields)) = self.focused_action() else {
            return;
        };
        action::spawn(&self.project.root, &coordinate, &key_name, fields, self.replies.0.clone());
    }

    fn refresh(&mut self, force: bool) {
        if force || self.last_refresh.elapsed() >= Duration::from_secs(1) {
            self.fleet = Fleet::load(&self.project);
            self.totals = Pane::ALL.map(|p| self.len(p));
            if self.critical_only {
                self.fleet.keep_critical();
            }
            if self.under_way_only {
                self.fleet.keep_under_way();
            }
            self.notify_health();
            self.last_refresh = Instant::now();
            for tab in TabId::all() {
                for &pane in tab.panes() {
                    let n = self.len(pane);
                    clamp(&mut self.cursors[pane as usize], n);
                }
            }
        }
    }
}

fn clamp(cursor: &mut usize, n: usize) {
    if n == 0 {
        *cursor = 0;
    } else if *cursor >= n {
        *cursor = n - 1;
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let project = project::Project::find(cli.dir.as_deref())?; // before raw mode, so an error prints plainly

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let result = run(&mut terminal, project);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

/// Serialize a rect of a rendered frame buffer to plain text — WYSIWYG.
fn region_text(buf: &ratatui::buffer::Buffer, area: ratatui::layout::Rect) -> (usize, String) {
    let lines = (area.top()..area.bottom())
        .map(|y| (area.left()..area.right()).map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(" ")).collect::<String>());
    ui::plain(lines)
}

/// Put text on the clipboard: `pbcopy` where it exists (macOS), else an OSC 52 escape, which the
/// terminal takes to its own clipboard, over ssh and through tmux (`set-clipboard on`) alike.
fn copy(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    match std::process::Command::new("pbcopy").stdin(std::process::Stdio::piped()).spawn() {
        Ok(mut child) => {
            child.stdin.take().expect("piped stdin").write_all(text.as_bytes())?;
            child.wait()?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut out = std::io::stdout();
            write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
            out.flush()
        }
        Err(e) => Err(e),
    }
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn run(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>, project: project::Project) -> Result<()> {
    let mut app = App::new(project);
    loop {
        // The yank capture must happen INSIDE the draw closure: draw() swaps the
        // terminal's buffers on return, so the frame buffer is the only place the
        // rendered cells exist.
        let yank = std::mem::take(&mut app.yank_requested);
        let mut yanked: Option<(usize, String)> = (yank == Some(YankScope::Pane)).then(|| ui::pane_text(&app));
        terminal.draw(|f| {
            ui::render(f, &app);
            if yank == Some(YankScope::Page) {
                let area = f.area();
                yanked = Some(region_text(f.buffer_mut(), area));
            }
        })?;
        if let Some((n, text)) = yanked {
            app.notify(copy(&text).map(|()| format!("⎘ yanked {n} lines")).map_err(|e| format!("yank failed: {e}")));
        }

        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(key) = event::read()? {
                app.handle_key(key);
            }
        }

        if let Ok(r) = app.replies.1.try_recv() {
            app.notify(r);
        }
        app.refresh(false);

        if app.quit {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{base64, Pane, TabId};

    #[test]
    fn every_pane_sits_in_one_fleet_slot_and_each_ring_names_its_slot_first() {
        let slots = TabId::all().map(|t| t.panes());
        let shown: Vec<Pane> = slots.iter().flat_map(|s| s.iter()).flat_map(|p| p.ring().iter().copied()).collect();
        for p in super::Pane::ALL {
            assert_eq!(shown.iter().filter(|s| **s == p).count(), 1, "{p:?} in exactly one slot");
        }
        for slot in slots.iter().flat_map(|s| s.iter()) {
            assert_eq!(slot.ring()[0], *slot, "{slot:?}'s ring starts at it");
        }
        assert_eq!(Pane::Dispatched.ring(), [Pane::Dispatched, Pane::HandOrders, Pane::Proposals, Pane::Held]);
        assert_eq!(Pane::Navigators.ring(), [Pane::Navigators, Pane::Boatswains]);
    }

    #[test]
    fn base64_pads_as_the_standard_does() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("⎘ PROJ-1\n".as_bytes()), "4o6YIFBST0otMQo=");
    }
}
