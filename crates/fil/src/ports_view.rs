//! `fil ports`: a `Response::Ports` answer shown as the DESIGN.md section 7.4 table, or as JSON.
//!
//! Everything in an answer that came from the host is untrusted: process names, working
//! directories and probe labels are chosen by whatever listens, and the host label of the
//! attached client by another client. Every such string goes through [`fil_proto::text`] before it
//! is shown or put in JSON ([`sanitize_inline`]), so no escape sequence or invisible character
//! reaches the terminal. The wire caps their length; the view does not rely on it.
//!
//! The renderers are pure: the clock and the time zone come in with [`ViewOptions`].

use std::collections::BTreeMap;

use fil_client::text::{format_utc, sanitize_inline};
use fil_proto::limits::MAX_PORTS_ROWS;
use fil_proto::msg::{
    AgentRow, ForwardRow, ListenerOwner, ListenerRow, PolicyLine, PortsIncomplete, PortsRow,
    ProbeKind, ProcessInfo, RefusedRow, RefusedWhat, Response, SessionSummary,
};
use fil_proto::mux::{BindAddr, BindFailure, ForwardKind, ListenState, Origin, PolicySetting};
use serde::Serialize;

use crate::forward_spec::{self, host_port};
use fil_proto::mux::reaches_loopback;

/// The JSON layout's version. A field is never renamed or retyped within a version.
pub const JSON_SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug)]
pub struct ViewOptions<'a> {
    /// The host as the user typed it; `None` for the daemon on this machine (inside a session).
    pub host: Option<&'a str>,
    /// The session this command runs in (`$FIL_SESSION`), when it runs in one. With no `host`,
    /// the hint under a listener leaves the session out for this one and names it for the others.
    pub current_session: Option<&'a str>,
    pub now_unix_ms: u64,
    /// Seconds east of UTC, for the times of day, when `zone` is `None`.
    pub utc_offset_secs: i32,
    /// The zone as a function of the instant (Unix seconds in, seconds east of UTC out), so a
    /// time from before a daylight-saving change is shown in the offset it had. When set it
    /// replaces `utc_offset_secs`.
    pub zone: Option<fn(i64) -> i32>,
    /// Color the text table (a terminal that wants it: not `NO_COLOR`, not `TERM=dumb`). The
    /// symbols and the layout are the same without it.
    pub color: bool,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("the daemon sent no answer to `fil ports`")]
    NoParts,
    #[error("unexpected answer from the daemon: {0}")]
    NotPorts(String),
}

/// All the rows of an answer, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortsAnswer {
    pub rows: Vec<PortsRow>,
    /// The list is cut: the daemon had more rows than an answer holds ([`MAX_PORTS_ROWS`]) and
    /// said so (`PortsPart::cut`), or more rows came than the protocol allows and the rest were
    /// dropped here.
    pub truncated: bool,
    /// The last part said no more were coming.
    pub complete: bool,
    /// The host could not find all its listeners, and why (any part that says so).
    pub incomplete: Option<PortsIncomplete>,
}

impl PortsAnswer {
    /// Collects the parts of one answer (`Response::ports` makes them; a daemon sends them in
    /// order).
    pub fn from_parts(parts: &[Response]) -> Result<Self, ViewError> {
        let mut rows = Vec::new();
        let mut truncated = false;
        let mut complete = false;
        let mut incomplete = None;
        if parts.is_empty() {
            return Err(ViewError::NoParts);
        }
        for p in parts {
            let Response::Ports { part, more } = p else {
                // Not the row text itself: a variant name only.
                return Err(ViewError::NotPorts(variant_name(p).to_string()));
            };
            incomplete = incomplete.or(part.incomplete);
            truncated |= part.cut;
            for row in &part.rows {
                if rows.len() == MAX_PORTS_ROWS {
                    truncated = true;
                    break;
                }
                rows.push(row.clone());
            }
            complete = !more;
        }
        Ok(Self {
            rows,
            truncated,
            complete,
            incomplete,
        })
    }
}

fn variant_name(r: &Response) -> &'static str {
    match r {
        Response::Sessions { .. } => "Sessions",
        Response::Done => "Done",
        Response::Killed { .. } => "Killed",
        Response::NoSuchSession => "NoSuchSession",
        Response::Forward(_) => "Forward",
        Response::Ports { .. } => "Ports",
        Response::Jobs { .. } => "Jobs",
    }
}

// ---- grouping ---------------------------------------------------------------------------------

#[derive(Default)]
struct SessionView<'a> {
    name: String,
    summary: Option<&'a SessionSummary>,
    forwards: Vec<&'a ForwardRow>,
    listeners: Vec<(&'a ListenerRow, &'a ProcessInfo)>,
    agent: Option<&'a AgentRow>,
    refused: Vec<&'a RefusedRow>,
}

struct View<'a> {
    sessions: Vec<SessionView<'a>>,
    mine: Vec<&'a ListenerRow>,
    other: Vec<&'a ListenerRow>,
    policy: Vec<&'a PolicyLine>,
}

fn group(rows: &[PortsRow]) -> View<'_> {
    let mut sessions: Vec<SessionView<'_>> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut slot = |name: &str, sessions: &mut Vec<SessionView<'_>>| -> usize {
        *index.entry(name.to_string()).or_insert_with(|| {
            sessions.push(SessionView {
                name: name.to_string(),
                ..SessionView::default()
            });
            sessions.len() - 1
        })
    };
    let (mut mine, mut other, mut policy) = (Vec::new(), Vec::new(), Vec::new());
    for row in rows {
        match row {
            PortsRow::Session(s) => {
                let i = slot(s.name.as_str(), &mut sessions);
                sessions[i].summary = Some(s);
            }
            PortsRow::Forward(f) => {
                let i = slot(f.session.as_str(), &mut sessions);
                sessions[i].forwards.push(f);
            }
            PortsRow::Agent(a) => {
                let i = slot(a.session.as_str(), &mut sessions);
                sessions[i].agent = Some(a);
            }
            PortsRow::Listener(l) => match &l.owner {
                ListenerOwner::Session { session, process } => {
                    let i = slot(session.as_str(), &mut sessions);
                    sessions[i].listeners.push((l, process));
                }
                ListenerOwner::Mine(_) => mine.push(l),
                ListenerOwner::Other => other.push(l),
            },
            PortsRow::Refused(r) => {
                let i = slot(r.session.as_str(), &mut sessions);
                sessions[i].refused.push(r);
            }
            PortsRow::Policy(p) => policy.push(p),
        }
    }
    View {
        sessions,
        mine,
        other,
        policy,
    }
}

/// A server-policy line of `fil ports` (DESIGN.md section 11.2). The refusal's `Display`
/// sanitizes what came from the host.
fn policy_line(p: &PolicyLine) -> String {
    match p {
        PolicyLine::Unreadable { file } => format!(
            "fil cannot read {} (some systems keep it root's alone): OpenSSH's defaults apply instead, so a -R beyond loopback is refused",
            sanitize_inline(file.as_str())
        ),
        PolicyLine::Partial { file, more: 0 } => format!(
            "the sshd mirror is incomplete: fil cannot read {}, which the sshd config includes",
            sanitize_inline(file.as_str())
        ),
        PolicyLine::Partial { file, more } => format!(
            "the sshd mirror is incomplete: fil cannot read {} and {more} more file{} the sshd config includes",
            sanitize_inline(file.as_str()),
            if *more == 1 { "" } else { "s" }
        ),
        // An sshd line fil cannot evaluate refuses only what the mirror would decide: a key
        // the policy file sets stands. The daemon does not say which keys are set, so the line
        // says where the exceptions come from instead of claiming everything.
        PolicyLine::DenyAll(r) if r.setting == PolicySetting::Unevaluable => format!(
            "every forward and the agent are refused, except what /etc/fil/policy.toml decides itself: {r}"
        ),
        PolicyLine::DenyAll(r) => format!("every forward and the agent are refused: {r}"),
        PolicyLine::Direct(r) => format!("direct mode is refused (attaches use the pipe): {r}"),
    }
}

/// What a session's refused row was for.
fn refused_what(r: &RefusedRow) -> String {
    match &r.what {
        RefusedWhat::Forward(spec) => sanitize_inline(forward_spec::format_flag(spec)),
        RefusedWhat::Agent => "agent forwarding".to_string(),
    }
}

// ---- small formatters -------------------------------------------------------------------------

/// `HH:MM` if `unix_ms` is on the same day as now in the view's zone, else `YYYY-MM-DD HH:MM`.
fn when(unix_ms: u64, o: &ViewOptions<'_>) -> String {
    let shift = |ms: u64| {
        let off = o
            .zone
            .map_or(o.utc_offset_secs, |zone| zone((ms / 1000) as i64));
        ms.saturating_add_signed(i64::from(off) * 1000)
    };
    let t = format_utc(shift(unix_ms));
    let now = format_utc(shift(o.now_unix_ms));
    // "2023-11-14 22:13:20 UTC"
    let (date, clock) = (&t[..10], &t[11..16]);
    if date == &now[..10] {
        clock.to_string()
    } else {
        format!("{date} {clock}")
    }
}

/// The LAST column: `now` for the last few seconds, a time of day later, `—` for none.
fn last_activity(unix_ms: u64, o: &ViewOptions<'_>) -> String {
    if unix_ms == 0 {
        "—".to_string()
    } else if o.now_unix_ms.saturating_sub(unix_ms) <= 5_000 {
        "now".to_string()
    } else {
        when(unix_ms, o)
    }
}

fn size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

fn process(p: &ProcessInfo) -> String {
    let name = sanitize_inline(p.name.as_str());
    let name = if name.trim().is_empty() {
        "(unnamed)".to_string()
    } else {
        name
    };
    match p.cwd.as_ref().map(|c| sanitize_inline(c.as_str())) {
        Some(cwd) if !cwd.is_empty() => format!("{name} (pid {}, {cwd})", p.pid),
        _ => format!("{name} (pid {})", p.pid),
    }
}

fn probe_kind(k: &ProbeKind) -> String {
    match k {
        ProbeKind::Tls => "TLS".to_string(),
        ProbeKind::Http { status } => format!("HTTP {status}"),
        ProbeKind::Postgres => "Postgres".to_string(),
        ProbeKind::Redis => "Redis".to_string(),
        ProbeKind::Unknown => "unrecognized service".to_string(),
    }
}

/// `HTTP 200 "Vite + React"`.
fn probe_text(p: &fil_proto::msg::Probe) -> String {
    let mut out = probe_kind(&p.kind);
    if let Some(label) = p.label.as_ref().map(|l| sanitize_inline(l.as_str()))
        && !label.is_empty()
    {
        out.push_str(&format!(" \"{label}\""));
    }
    out
}

/// Why a bind failed, in words (also `fil forward`'s, when it waits).
pub fn bind_failure_text(b: BindFailure) -> &'static str {
    bind_failure(b)
}

fn bind_failure(b: BindFailure) -> &'static str {
    match b {
        BindFailure::AddrInUse => "the port is already in use",
        BindFailure::PermissionDenied => "permission denied (a privileged port?)",
        BindFailure::AddrNotAvailable => "the address is not available on that machine",
        BindFailure::Other => "the bind failed",
        BindFailure::Policy => "refused by server policy",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Laptop,
    Remote,
}

/// A bind address with its port, the loopback default named as each side knows it.
fn bind_endpoint(bind: BindAddr, port: u16, side: Side) -> String {
    match bind {
        BindAddr::Loopback => match side {
            Side::Laptop => format!("localhost:{port}"),
            Side::Remote => format!("127.0.0.1:{port}"),
        },
        BindAddr::Any => format!("*:{port}"),
        BindAddr::Ip(ip) => host_port(&ip.to_string(), port),
        BindAddr::Withheld(_) => format!("{}:{port}", fil_proto::mux::WITHHELD_TARGET),
    }
}

/// Where the forward's listener is, and the port it really got (a `-R 0` learns it).
fn listener_side(kind: ForwardKind) -> Side {
    match kind {
        ForwardKind::Local | ForwardKind::Dynamic => Side::Laptop,
        ForwardKind::Remote => Side::Remote,
    }
}

fn listening_port(f: &ForwardRow) -> u16 {
    match f.listen {
        Some(ListenState::Listening { port }) => port.get(),
        _ => f.spec.port(),
    }
}

fn exposed_listener(addr: std::net::IpAddr) -> bool {
    !reaches_loopback(addr)
}

// ---- text -------------------------------------------------------------------------------------
//
// One table of every forward, a quieter one of the other listeners, and short blocks for the
// agent, policy refusals and notes. States are a symbol and a word, colored on a terminal
// (`ViewOptions::color`); the symbols stay without color, so piped output reads the same.

/// An SGR color for a cell, or none.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Green,
    Yellow,
    Red,
    Magenta,
    Cyan,
    Gray,
}

impl Tone {
    fn code(self) -> Option<&'static str> {
        match self {
            Tone::Plain => None,
            Tone::Green => Some("32"),
            Tone::Yellow => Some("33"),
            Tone::Red => Some("31"),
            Tone::Magenta => Some("35"),
            Tone::Cyan => Some("36"),
            Tone::Gray => Some("90"),
        }
    }
}

struct Cell {
    text: String,
    tone: Tone,
}

fn cell(text: impl Into<String>, tone: Tone) -> Cell {
    Cell {
        text: text.into(),
        tone,
    }
}

struct Row {
    cells: Vec<Cell>,
    /// This session's row: bold.
    bold: bool,
}

/// `text` in `tone` (bold too when `bold`), or as it is without color.
fn paint(text: &str, tone: Tone, bold: bool, o: &ViewOptions<'_>) -> String {
    if !o.color || text.is_empty() {
        return text.to_string();
    }
    let codes: Vec<&str> = bold.then_some("1").into_iter().chain(tone.code()).collect();
    if codes.is_empty() {
        text.to_string()
    } else {
        format!("\x1b[{}m{text}\x1b[0m", codes.join(";"))
    }
}

/// A table: the header in gray, every column as wide as its widest cell, the last unpadded, no
/// trailing space.
fn table(head: &[&str], rows: &[Row], o: &ViewOptions<'_>, out: &mut String) {
    let mut w: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    // The marker column keeps its place whether or not this session has a row here, so every
    // table lines up.
    if head.first() == Some(&"") {
        w[0] = 1;
    }
    for r in rows {
        for (w, c) in w.iter_mut().zip(&r.cells) {
            *w = (*w).max(c.text.chars().count());
        }
    }
    let line = |cells: Vec<(&str, Tone)>, bold: bool| {
        let mut s = String::from(" ");
        let last = cells.len().saturating_sub(1);
        for (i, (text, tone)) in cells.into_iter().enumerate() {
            s.push(' ');
            s.push_str(&paint(text, tone, bold, o));
            if i < last {
                s.push_str(&" ".repeat(w[i] - text.chars().count() + 1));
            }
        }
        let trimmed = s.trim_end().len();
        s.truncate(trimmed);
        s.push('\n');
        s
    };
    out.push_str(&line(
        head.iter().map(|h| (*h, Tone::Gray)).collect(),
        false,
    ));
    for r in rows {
        out.push_str(&line(
            r.cells.iter().map(|c| (c.text.as_str(), c.tone)).collect(),
            r.bold,
        ));
    }
}

fn section(title: &str, o: &ViewOptions<'_>, out: &mut String) {
    out.push('\n');
    out.push(' ');
    out.push_str(&paint(title, Tone::Plain, true, o));
    out.push('\n');
}

/// `▶` for this session's rows.
fn marker(current: bool) -> Cell {
    if current {
        cell("▶", Tone::Cyan)
    } else {
        cell("", Tone::Plain)
    }
}

fn session_cell(name: &str, current: bool) -> Cell {
    cell(
        sanitize_inline(name),
        if current { Tone::Cyan } else { Tone::Gray },
    )
}

fn is_current(name: &str, o: &ViewOptions<'_>) -> bool {
    o.current_session.is_some_and(|c| c == name)
}

/// A forward's state: a symbol and a word, and its tone (the arrow takes it too).
fn forward_state(f: &ForwardRow) -> (String, Tone) {
    let bad = |word: &str| (format!("✖ {word}"), Tone::Red);
    match (&f.listen, &f.policy) {
        (_, Some(_)) | (Some(ListenState::Failed(BindFailure::Policy)), _) => bad("refused"),
        (Some(ListenState::Failed(BindFailure::AddrInUse)), _) => bad("port in use"),
        (Some(ListenState::Failed(BindFailure::PermissionDenied)), _) => bad("denied"),
        (Some(ListenState::Failed(BindFailure::AddrNotAvailable)), _) => bad("no address"),
        (Some(ListenState::Failed(BindFailure::Other)), _) => bad("failed"),
        _ if f.origin == Origin::Request && !f.consented => {
            ("? confirm".to_string(), Tone::Magenta)
        }
        (None, _) => ("◌ waiting".to_string(), Tone::Yellow),
        (Some(ListenState::Listening { .. }), _) => ("● listening".to_string(), Tone::Green),
    }
}

/// The SERVICE column of a forward: what is behind it, then whatever needs saying, short.
fn forward_notes(f: &ForwardRow, o: &ViewOptions<'_>) -> (String, bool) {
    let spec = &f.spec;
    let port = listening_port(f);
    let bind_side = listener_side(spec.kind());
    let mut notes: Vec<String> = Vec::new();
    let mut warn = false;
    match spec.kind() {
        ForwardKind::Local if f.target_other_user => {
            warn = true;
            notes.push("⚠ another user's listener holds this target".to_string());
        }
        ForwardKind::Local if f.target_unknown => {
            notes.push("owner unknown (scan incomplete)".to_string())
        }
        ForwardKind::Local => {
            if let Some(p) = &f.owner {
                notes.push(process(p));
            }
        }
        ForwardKind::Remote => {}
        ForwardKind::Dynamic => notes.push("SOCKS".to_string()),
    }
    if let Some(p) = &f.probe {
        notes.push(probe_text(p));
        // A web server on the far end of a `-L` is reached at this machine's address.
        if spec.kind() == ForwardKind::Local && matches!(p.kind, ProbeKind::Http { .. }) {
            let host = match spec.bind() {
                BindAddr::Ip(ip) if !ip.is_unspecified() => ip.to_string(),
                _ => "localhost".to_string(),
            };
            notes.push(format!("http://{}", host_port(&host, port)));
        }
    }
    match (&f.listen, &f.policy) {
        (_, Some(r)) => notes.push(format!("server policy: {r}")),
        (Some(ListenState::Failed(why)), None) => {
            let side = match bind_side {
                Side::Laptop => "on your machine",
                Side::Remote => "on the host",
            };
            // The state says "port in use" already: only where.
            notes.push(if *why == BindFailure::AddrInUse {
                side.to_string()
            } else {
                format!("{} {side}", bind_failure(*why))
            });
        }
        (None, None) if !(f.origin == Origin::Request && !f.consented) => {
            notes.push(match bind_side {
                Side::Laptop => "no client has bound it".to_string(),
                Side::Remote => "not listening yet".to_string(),
            });
        }
        _ => {}
    }
    if f.origin == Origin::Request {
        notes.push(if f.consented {
            "asked for by the host, confirmed".to_string()
        } else {
            "asked for by the host, not confirmed".to_string()
        });
    }
    if forward_spec::is_exposed(spec) {
        warn = true;
        notes.push("⚠ reachable from the network".to_string());
    }
    if f.peers_refused > 0 {
        notes.push(format!(
            "{} connection{} refused: not your user (remote_peers = same-user)",
            f.peers_refused,
            if f.peers_refused == 1 { "" } else { "s" }
        ));
    }
    if let Some(s) = &f.socks_refused {
        warn = true;
        notes.push(format!(
            "⚠ policy refused {} SOCKS connection{} (latest: {})",
            s.count,
            if s.count == 1 { "" } else { "s" },
            s.last
        ));
    }
    if f.waiting > 0 {
        notes.push(format!("{} waiting for the link", f.waiting));
    }
    if spec.port() == 0 && spec.kind() == ForwardKind::Remote {
        notes.push("a free port".to_string());
    }
    if f.conns > 0 || f.bytes_down > 0 || f.bytes_up > 0 {
        notes.push(format!(
            "{} open · {}↓ {}↑ · {}",
            f.conns,
            size(f.bytes_down),
            size(f.bytes_up),
            last_activity(f.last_unix_ms, o)
        ));
    }
    (notes.join(" · "), warn)
}

fn forward_table_row(f: &ForwardRow, o: &ViewOptions<'_>) -> Row {
    let spec = &f.spec;
    let port = listening_port(f);
    let own = bind_endpoint(spec.bind(), port, listener_side(spec.kind()));
    let (here, arrow, there) = match (spec.kind(), spec.target()) {
        (ForwardKind::Local, Some(t)) => (
            own,
            "━━▶",
            host_port(&sanitize_inline(t.host.to_string()), t.port.get()),
        ),
        (ForwardKind::Remote, Some(t)) => (
            host_port(&sanitize_inline(t.host.to_string()), t.port.get()),
            "◀━━",
            own,
        ),
        // The client kept a target beyond loopback to itself.
        (ForwardKind::Remote, None) => (fil_proto::mux::WITHHELD_TARGET.to_string(), "◀━━", own),
        _ => (own, "", String::new()),
    };
    let there = if f.target_other_user {
        format!("{there} ⚠")
    } else {
        there
    };
    let (state, tone) = forward_state(f);
    let (notes, warn) = forward_notes(f, o);
    let current = is_current(f.session.as_str(), o);
    Row {
        cells: vec![
            marker(current),
            session_cell(f.session.as_str(), current),
            cell(spec.kind().flag(), Tone::Plain),
            cell(here, Tone::Plain),
            cell(arrow, tone),
            cell(
                there,
                if f.target_other_user {
                    Tone::Yellow
                } else {
                    Tone::Plain
                },
            ),
            cell(state, tone),
            cell(notes, if warn { Tone::Yellow } else { Tone::Gray }),
        ],
        bold: current,
    }
}

/// A row of a listener on the host that no forward points at.
fn listener_table_row(
    l: &ListenerRow,
    session: Option<&str>,
    who: Option<String>,
    o: &ViewOptions<'_>,
) -> Row {
    let exposed = exposed_listener(l.addr);
    let mut addr = l.addr.to_string();
    if exposed {
        addr.push_str(" ⚠");
    }
    let mut notes = Vec::new();
    if let Some(p) = &l.probe {
        notes.push(probe_text(p));
    }
    if exposed {
        notes.push("⚠ reachable from the network".to_string());
    }
    if l.since_unix_ms != 0 {
        notes.push(since(l, o));
    }
    if let Some(s) = session {
        notes.push(format!("to forward: {}", forward_hint(l.port.get(), s, o)));
    }
    let current = session.is_some_and(|s| is_current(s, o));
    Row {
        cells: vec![
            marker(current),
            cell(l.port.get().to_string(), Tone::Plain),
            cell(addr, if exposed { Tone::Yellow } else { Tone::Plain }),
            match session {
                Some(s) => session_cell(s, current),
                None => cell("·", Tone::Gray),
            },
            cell(who.unwrap_or_default(), Tone::Plain),
            cell(
                notes.join(" · "),
                if exposed { Tone::Yellow } else { Tone::Gray },
            ),
        ],
        bold: current,
    }
}

fn since(l: &ListenerRow, o: &ViewOptions<'_>) -> String {
    format!("since {}", when(l.since_unix_ms, o))
}

/// A session's line under the title: whether a client is attached, and from where.
fn session_line(s: &SessionView<'_>, o: &ViewOptions<'_>) -> Row {
    let current = is_current(&s.name, o);
    let state = match s.summary.map(|s| &s.attached) {
        Some(Some(a)) => cell(
            format!(
                "attached from {} since {}",
                sanitize_inline(a.host.as_str()),
                when(a.since_unix_ms, o)
            ),
            Tone::Green,
        ),
        Some(None) => cell("not attached", Tone::Gray),
        None => cell("", Tone::Plain),
    };
    Row {
        cells: vec![marker(current), session_cell(&s.name, current), state],
        bold: current,
    }
}

/// The answer as one table of forwards across every session, this session's first.
pub fn render_text(answer: &PortsAnswer, o: &ViewOptions<'_>) -> String {
    let view = group(&answer.rows);
    let mut out = String::new();

    // The title, and a line per session.
    let n = view.sessions.len();
    let mut title = format!(
        "fil ports · {} · {n} session{}",
        o.host.map_or("this machine".to_string(), sanitize_inline),
        if n == 1 { "" } else { "s" }
    );
    if let Some(c) = o.current_session {
        title.push_str(&format!(" · you are in {}", sanitize_inline(c)));
    }
    out.push(' ');
    out.push_str(&paint(&title, Tone::Plain, true, o));
    out.push('\n');
    // This session first, then the others in the daemon's order.
    let mut sessions: Vec<&SessionView<'_>> = view.sessions.iter().collect();
    sessions.sort_by_key(|s| !is_current(&s.name, o));
    if sessions.is_empty() {
        out.push_str("    no sessions\n");
    } else {
        let rows: Vec<Row> = sessions.iter().map(|s| session_line(s, o)).collect();
        let mut t = String::new();
        table(&["", "", ""], &rows, o, &mut t);
        // The empty header line of a table with no headings.
        out.push_str(t.split_once('\n').map_or("", |(_, rest)| rest));
    }

    // Every forward.
    let forwards: Vec<&ForwardRow> = sessions
        .iter()
        .flat_map(|s| s.forwards.iter().copied())
        .collect();
    section("FORWARDS", o, &mut out);
    if forwards.is_empty() {
        out.push_str("    none\n");
    } else {
        let rows: Vec<Row> = forwards.iter().map(|f| forward_table_row(f, o)).collect();
        table(
            &[
                "",
                "SESSION",
                "KIND",
                "ON YOUR MACHINE",
                "",
                "ON THE HOST",
                "STATE",
                "SERVICE",
            ],
            &rows,
            o,
            &mut out,
        );
    }

    // The listeners on the host that no forward points at: the sessions' first, then the
    // user's others.
    let mut rows: Vec<Row> = Vec::new();
    for s in &sessions {
        for (l, p) in &s.listeners {
            rows.push(listener_table_row(l, Some(&s.name), Some(process(p)), o));
        }
    }
    for l in &view.mine {
        let who = match &l.owner {
            ListenerOwner::Mine(Some(p)) => process(p),
            _ => "owner unknown".to_string(),
        };
        rows.push(listener_table_row(l, None, Some(who), o));
    }
    if !rows.is_empty() {
        section("ALSO LISTENING ON THE HOST", o, &mut out);
        table(
            &["", "PORT", "ADDRESS", "SESSION", "PROCESS", "SERVICE"],
            &rows,
            o,
            &mut out,
        );
    }
    if !view.other.is_empty() {
        let exposed = view
            .other
            .iter()
            .filter(|l| exposed_listener(l.addr))
            .count();
        let mut line = format!(
            "    + {} port{} held by other users",
            view.other.len(),
            if view.other.len() == 1 { "" } else { "s" }
        );
        if exposed > 0 {
            line.push_str(&format!(", {exposed} reachable from the network"));
        }
        line.push_str(" (fil ports --json lists them)");
        out.push('\n');
        out.push_str(&paint(&line, Tone::Gray, false, o));
        out.push('\n');
    }

    // The agent, per session.
    let agents: Vec<Row> = sessions
        .iter()
        .filter_map(|s| s.agent.map(|a| (s, a)))
        .map(|(s, a)| {
            let current = is_current(&s.name, o);
            Row {
                cells: vec![
                    marker(current),
                    session_cell(&s.name, current),
                    cell(
                        format!(
                            "relayed to your machine · {} open · {} request{} · last used {}",
                            a.conns,
                            a.requests,
                            if a.requests == 1 { "" } else { "s" },
                            match last_activity(a.last_unix_ms, o).as_str() {
                                "—" => "never".to_string(),
                                t => t.to_string(),
                            }
                        ),
                        Tone::Plain,
                    ),
                ],
                bold: current,
            }
        })
        .collect();
    if !agents.is_empty() {
        section("AGENT", o, &mut out);
        let mut t = String::new();
        table(&["", "", ""], &agents, o, &mut t);
        out.push_str(t.split_once('\n').map_or("", |(_, rest)| rest));
    }

    // What server policy refused, per session.
    let refused: Vec<Row> = sessions
        .iter()
        .flat_map(|s| s.refused.iter().map(move |r| (s, r)))
        .map(|(s, r)| {
            let current = is_current(&s.name, o);
            Row {
                cells: vec![
                    marker(current),
                    session_cell(&s.name, current),
                    cell(refused_what(r), Tone::Plain),
                    cell("✖", Tone::Red),
                    cell(r.why.to_string(), Tone::Gray),
                ],
                bold: current,
            }
        })
        .collect();
    if !refused.is_empty() {
        section("REFUSED BY SERVER POLICY", o, &mut out);
        let mut t = String::new();
        table(&["", "", "", "", ""], &refused, o, &mut t);
        out.push_str(t.split_once('\n').map_or("", |(_, rest)| rest));
    }

    if !view.policy.is_empty() {
        section("SERVER POLICY", o, &mut out);
        for p in &view.policy {
            out.push_str("    ");
            out.push_str(&paint(
                &format!("⚠ {}", policy_line(p)),
                Tone::Yellow,
                false,
                o,
            ));
            out.push('\n');
        }
    }

    let mut notes = Vec::new();
    if answer.truncated {
        notes.push(format!(
            "(the list is cut at {MAX_PORTS_ROWS} rows: there are more)"
        ));
    }
    if !answer.complete {
        notes.push("(the answer ended early: some rows may be missing)".to_string());
    }
    if let Some(why) = answer.incomplete {
        notes.push(incomplete_note(why));
    }
    if !notes.is_empty() {
        out.push('\n');
        for n in notes {
            out.push_str("    ");
            out.push_str(&paint(&n, Tone::Gray, false, o));
            out.push('\n');
        }
    }
    out
}

/// The one command that would forward a listener's port, runnable where `fil ports` was run:
/// from the laptop it names the host and the session; inside the session it needs neither; on
/// the host, outside any session, it names the session through `$FIL_SESSION`. The host is what
/// the user typed, the session a validated name, and both are cleaned and quoted for a shell.
fn forward_hint(port: u16, session: &str, o: &ViewOptions<'_>) -> String {
    let session = sanitize_inline(session);
    match (o.host, o.current_session) {
        (Some(host), _) => {
            // A session name may start with `-`, which the command line would read as an option
            // (`--rm`): after `--`, it is only ever a session.
            let tail = if session.starts_with('-') {
                format!("-L {port} -- {}", shell_word(&session))
            } else {
                format!("{} -L {port}", shell_word(&session))
            };
            format!("fil forward {} {tail}", shell_word(&sanitize_inline(host)))
        }
        (None, Some(current)) if sanitize_inline(current) == session => {
            format!("fil forward -L {port}")
        }
        (None, _) => format!("FIL_SESSION={} fil forward -L {port}", shell_word(&session)),
    }
}

/// `word` as one shell word: as it is when it has only characters a shell leaves alone, else in
/// single quotes. (A host the user typed is the user's, but it is pasted into a command line.)
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '@' | '.' | '_' | '-' | ':' | '%' | '+' | '=' | ',' | '/')
        });
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The note under an answer whose listeners are not all there. With a timeout or no discovery,
/// none are shown; otherwise some may be missing.
fn incomplete_note(why: PortsIncomplete) -> String {
    match why {
        PortsIncomplete::NoSocketTable => {
            "(incomplete: the host's socket table could not be read; listeners may be missing)"
        }
        PortsIncomplete::Bounded => {
            "(incomplete: the scan on the host stopped at one of its bounds; listeners may be missing)"
        }
        PortsIncomplete::TimedOut => {
            "(no listeners shown: the scan on the host did not finish in time)"
        }
        PortsIncomplete::Unsupported => {
            "(no listeners shown: fil finds listeners on Linux hosts only)"
        }
    }
    .to_string()
}

fn incomplete_json(why: PortsIncomplete) -> &'static str {
    match why {
        PortsIncomplete::NoSocketTable => "no_socket_table",
        PortsIncomplete::Bounded => "bounded",
        PortsIncomplete::TimedOut => "timed_out",
        PortsIncomplete::Unsupported => "unsupported",
    }
}

// ---- JSON -------------------------------------------------------------------------------------

#[derive(Serialize)]
struct JsonOut {
    schema: u32,
    host: Option<String>,
    truncated: bool,
    complete: bool,
    /// Why the listeners may be incomplete: `"no_socket_table"`, `"bounded"`, `"timed_out"`,
    /// `"unsupported"`; `null` when they are all there.
    incomplete: Option<&'static str>,
    sessions: Vec<JsonSession>,
    host_listeners: Vec<JsonListener>,
    /// The `fil ports` lines about the host's server policy, as text (sanitized).
    server_policy: Vec<String>,
}

#[derive(Serialize)]
struct JsonSession {
    name: String,
    term: Option<String>,
    attached: Option<JsonAttached>,
    agent: Option<JsonAgent>,
    forwards: Vec<JsonForward>,
    listeners: Vec<JsonListener>,
    /// What server policy refused in this run.
    refused: Vec<JsonRefused>,
}

#[derive(Serialize)]
struct JsonRefused {
    /// The spec as `-L`/`-R`/`-D` read it, or `"agent"`.
    what: String,
    /// The deciding setting and its source (sanitized).
    reason: String,
}

#[derive(Serialize)]
struct JsonAttached {
    host: String,
    since_unix_ms: u64,
}

#[derive(Serialize)]
struct JsonAgent {
    connections: u32,
    requests: u64,
    last_unix_ms: Option<u64>,
}

#[derive(Serialize)]
struct JsonForward {
    id: u32,
    kind: &'static str,
    /// The spec in its full form, as `-L`/`-R`/`-D` read it.
    spec: String,
    /// `"loopback"`, `"any"` or an IP address.
    bind: String,
    port: u16,
    target: Option<JsonTarget>,
    origin: &'static str,
    consented: bool,
    listen: Option<JsonListen>,
    /// The listener is beyond loopback.
    exposed: bool,
    connections: u32,
    waiting: u32,
    bytes_down: u64,
    bytes_up: u64,
    last_unix_ms: Option<u64>,
    owner: Option<JsonProcess>,
    probe: Option<JsonProbe>,
    /// Another user's listener takes the `-L` target on the host (a port squat).
    target_other_user: bool,
    /// Who holds the `-L` target could not be told: the host's scan was incomplete.
    target_unknown: bool,
    /// Server policy refuses this forward now: the deciding setting and its source.
    policy: Option<String>,
    /// `-R` connections refused under `remote_peers = "same-user"` (a count only).
    peers_refused: u32,
    /// A `-D`: the SOCKS connections server policy refused in this client's run.
    socks_refused: Option<JsonSocksRefused>,
}

#[derive(Serialize)]
struct JsonSocksRefused {
    count: u32,
    /// The latest one's deciding setting and its source (sanitized); no target.
    reason: String,
}

#[derive(Serialize)]
struct JsonTarget {
    host: String,
    port: u16,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum JsonListen {
    Listening { port: u16 },
    Failed { reason: &'static str },
}

#[derive(Serialize)]
struct JsonProcess {
    pid: u32,
    name: String,
    cwd: Option<String>,
}

#[derive(Serialize)]
struct JsonProbe {
    kind: &'static str,
    http_status: Option<u16>,
    label: Option<String>,
}

#[derive(Serialize)]
struct JsonListener {
    addr: String,
    port: u16,
    /// `"session"`, `"mine"` or `"other"`.
    scope: &'static str,
    exposed: bool,
    process: Option<JsonProcess>,
    since_unix_ms: Option<u64>,
    probe: Option<JsonProbe>,
}

fn nonzero(ms: u64) -> Option<u64> {
    (ms != 0).then_some(ms)
}

fn json_process(p: &ProcessInfo) -> JsonProcess {
    JsonProcess {
        pid: p.pid,
        name: sanitize_inline(p.name.as_str()),
        cwd: p.cwd.as_ref().map(|c| sanitize_inline(c.as_str())),
    }
}

fn json_probe(p: &fil_proto::msg::Probe) -> JsonProbe {
    let (kind, http_status) = match p.kind {
        ProbeKind::Tls => ("tls", None),
        ProbeKind::Http { status } => ("http", Some(status)),
        ProbeKind::Postgres => ("postgres", None),
        ProbeKind::Redis => ("redis", None),
        ProbeKind::Unknown => ("unknown", None),
    };
    JsonProbe {
        kind,
        http_status,
        label: p.label.as_ref().map(|l| sanitize_inline(l.as_str())),
    }
}

fn json_bind(b: BindAddr) -> String {
    match b {
        BindAddr::Loopback => "loopback".to_string(),
        BindAddr::Any => "any".to_string(),
        BindAddr::Ip(ip) => ip.to_string(),
        BindAddr::Withheld(_) => "withheld".to_string(),
    }
}

fn json_forward(f: &ForwardRow) -> JsonForward {
    let spec = &f.spec;
    JsonForward {
        id: f.id.0,
        kind: match spec.kind() {
            ForwardKind::Local => "local",
            ForwardKind::Remote => "remote",
            ForwardKind::Dynamic => "dynamic",
        },
        spec: forward_spec::format_flag(spec),
        bind: json_bind(spec.bind()),
        port: spec.port(),
        target: spec.target().map(|t| JsonTarget {
            host: t.host.to_string(),
            port: t.port.get(),
        }),
        origin: match f.origin {
            Origin::Client => "client",
            Origin::Request => "request",
        },
        consented: f.consented,
        listen: f.listen.map(|l| match l {
            ListenState::Listening { port } => JsonListen::Listening { port: port.get() },
            ListenState::Failed(why) => JsonListen::Failed {
                reason: match why {
                    BindFailure::AddrInUse => "addr_in_use",
                    BindFailure::PermissionDenied => "permission_denied",
                    BindFailure::AddrNotAvailable => "addr_not_available",
                    BindFailure::Other => "other",
                    BindFailure::Policy => "policy",
                },
            },
        }),
        exposed: forward_spec::is_exposed(spec),
        connections: f.conns,
        waiting: f.waiting,
        bytes_down: f.bytes_down,
        bytes_up: f.bytes_up,
        last_unix_ms: nonzero(f.last_unix_ms),
        owner: f.owner.as_ref().map(json_process),
        probe: f.probe.as_ref().map(json_probe),
        target_other_user: f.target_other_user,
        target_unknown: f.target_unknown,
        policy: f.policy.as_ref().map(|r| r.to_string()),
        peers_refused: f.peers_refused,
        socks_refused: f.socks_refused.as_ref().map(|s| JsonSocksRefused {
            count: s.count,
            reason: s.last.to_string(),
        }),
    }
}

fn json_listener(l: &ListenerRow) -> JsonListener {
    let (scope, process) = match &l.owner {
        ListenerOwner::Session { process, .. } => ("session", Some(json_process(process))),
        ListenerOwner::Mine(p) => ("mine", p.as_ref().map(json_process)),
        ListenerOwner::Other => ("other", None),
    };
    JsonListener {
        addr: l.addr.to_string(),
        port: l.port.get(),
        scope,
        exposed: exposed_listener(l.addr),
        process,
        since_unix_ms: nonzero(l.since_unix_ms),
        probe: l.probe.as_ref().map(json_probe),
    }
}

/// The answer as JSON (pretty-printed, a trailing newline). The layout is [`JSON_SCHEMA`]; times
/// are Unix milliseconds, so the options' clock and zone are not used, only the host.
pub fn render_json(answer: &PortsAnswer, o: &ViewOptions<'_>) -> String {
    let view = group(&answer.rows);
    let out = JsonOut {
        schema: JSON_SCHEMA,
        host: o.host.map(sanitize_inline),
        truncated: answer.truncated,
        complete: answer.complete,
        incomplete: answer.incomplete.map(incomplete_json),
        sessions: view
            .sessions
            .iter()
            .map(|s| JsonSession {
                name: sanitize_inline(&s.name),
                term: s.summary.map(|s| sanitize_inline(s.term.as_str())),
                attached: s
                    .summary
                    .and_then(|s| s.attached.as_ref())
                    .map(|a| JsonAttached {
                        host: sanitize_inline(a.host.as_str()),
                        since_unix_ms: a.since_unix_ms,
                    }),
                agent: s.agent.map(|a| JsonAgent {
                    connections: a.conns,
                    requests: a.requests,
                    last_unix_ms: nonzero(a.last_unix_ms),
                }),
                forwards: s.forwards.iter().map(|f| json_forward(f)).collect(),
                listeners: s.listeners.iter().map(|(l, _)| json_listener(l)).collect(),
                refused: s
                    .refused
                    .iter()
                    .map(|r| JsonRefused {
                        what: match &r.what {
                            RefusedWhat::Forward(spec) => {
                                sanitize_inline(forward_spec::format_flag(spec))
                            }
                            RefusedWhat::Agent => "agent".to_string(),
                        },
                        reason: r.why.to_string(),
                    })
                    .collect(),
            })
            .collect(),
        host_listeners: view
            .mine
            .iter()
            .chain(&view.other)
            .map(|l| json_listener(l))
            .collect(),
        server_policy: view.policy.iter().map(|p| policy_line(p)).collect(),
    };
    let mut text = serde_json::to_string_pretty(&out).expect("plain data serializes");
    text.push('\n');
    text
}
