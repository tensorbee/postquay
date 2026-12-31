use crate::coordinator::label;
use crate::model::{Action, App, Dialog, Phase, ROSTER_PAGE};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};

/// Rendering options shared by the demo and the live view (F-058).
///
/// `plain` selects the ASCII glyph set for chrome (borders, arrows and dots)
/// without changing any data, selection or confirmation
/// semantics. User text keeps its Unicode content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    pub color: bool,
    pub plain: bool,
}

impl RenderOptions {
    pub const fn colored(color: bool) -> Self {
        Self {
            color,
            plain: false,
        }
    }

    pub const fn plain() -> Self {
        Self {
            color: false,
            plain: true,
        }
    }
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self::colored(true)
    }
}

/// Replace the Unicode chrome glyphs with their ASCII equivalents in place.
/// User text is never rewritten, so a Unicode channel name or message stays
/// readable in plain mode.
fn ascii_cells(f: &mut Frame) {
    for cell in &mut f.buffer_mut().content {
        let symbol = cell.symbol();
        let mut chars = symbol.chars();
        let Some(character) = chars.next() else {
            continue;
        };
        if chars.next().is_some() {
            continue;
        }
        let replacement = match character {
            '\u{2500}'..='\u{257f}' => match character {
                '\u{2502}' | '\u{2503}' => "|",
                '\u{2500}' | '\u{2501}' => "-",
                _ => "+",
            },
            '●' | '•' => "*",
            '↑' => "^",
            '↓' => "v",
            '←' => "<",
            '→' => ">",
            '↔' => "-",
            '·' => ".",
            '—' | '–' => "-",
            '›' | '▸' => ">",
            '▏' => "|",
            '█' => "#",
            '…' => ".",
            '×' => "x",
            '✓' => "+",
            '✗' => "x",
            _ => continue,
        };
        cell.set_symbol(replacement);
    }
}

const BG: Color = Color::Rgb(11, 18, 31);
const PANEL: Color = Color::Rgb(17, 29, 47);
const BAR: Color = Color::Rgb(26, 43, 67);
const ACTIVE: Color = Color::Rgb(28, 65, 76);
const MINT: Color = Color::Rgb(100, 231, 193);
const SKY: Color = Color::Rgb(145, 188, 255);
const MUTED: Color = Color::Rgb(158, 177, 203);
const TEXT: Color = Color::Rgb(229, 237, 251);
const GOLD: Color = Color::Rgb(255, 207, 133);
const ROSE: Color = Color::Rgb(255, 146, 156);

fn tag(s: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(s.into(), Style::new().fg(color).bold())
}
fn card(title: String, color: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(BAR))
        .title(tag(format!(" {title} "), color))
        .padding(ratatui::widgets::Padding::horizontal(1))
        .bg(PANEL)
}

pub fn draw(f: &mut Frame, app: &App, options: RenderOptions) {
    let area = f.area();
    f.render_widget(Block::new().bg(BG).fg(TEXT), area);
    if crate::tui::LiveState::is_too_small(area.width, area.height) {
        f.render_widget(
            Paragraph::new("Postquay  /  Resize to 64 x 20 or larger").wrap(Wrap { trim: true }),
            area,
        );
    } else {
        let [header, counts, body, note, keys] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(11),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .areas(area);
        let (net, tone) = if app.paused {
            ("Paused", GOLD)
        } else if app.offline {
            ("Offline", ROSE)
        } else {
            ("Online", MINT)
        };
        let mut head = vec![
            tag("  POSTQUAY    ", MINT),
            tag("SANDBOX    ", SKY),
            tag(format!("● {net}"), tone),
        ];
        if area.width >= 80 {
            head.push("      DigitalOcean  /  London  ·  demo".fg(MUTED));
        }
        f.render_widget(Paragraph::new(Line::from(head)).bg(BAR), header);
        let running = app
            .channels
            .iter()
            .filter(|c| app.status(c) == "running")
            .count();
        let queued = app.channels.iter().filter(|c| c.pending).count();
        let threads: usize = app
            .channels
            .iter()
            .filter(|c| c.phase == Phase::Open)
            .map(|c| c.messages.len())
            .sum();
        let stats = Line::from(vec![
            tag(format!("  {}", app.channels.len()), TEXT),
            " channels    ".into(),
            tag(running.to_string(), MINT),
            " running    ".into(),
            tag(threads.to_string(), SKY),
            " threads    ".into(),
            tag(queued.to_string(), GOLD),
            " queued".into(),
        ]);
        f.render_widget(Paragraph::new(stats).fg(MUTED), counts);
        let body = body.inner(Margin::new(1, 0));
        let sidebar = if area.width >= 96 { 31 } else { 22 };
        let [left, right] = Layout::horizontal([Constraint::Length(sidebar), Constraint::Fill(1)])
            .spacing(1)
            .areas(body);
        sidebar_view(f, app, left);
        detail(f, app, right);
        f.render_widget(Paragraph::new(format!("  {}", app.notice)).fg(GOLD), note);
        let controls = vec![
            "  ↑↓ Channel  ←→ Thread  S Start/stop  N New  J Join  V Leave".into(),
            " C Coordinator  H Handover  T Transfer  B Bind  A Add  I People".into(),
            " L Detach D Remove  R Restore  G +7d  P Pause  O Offline Q Quit".into(),
        ];
        f.render_widget(Paragraph::new(controls).fg(MUTED).bg(BAR), keys);
        if let Some(dialog) = &app.dialog {
            popup(f, app, dialog);
        }
    }
    if !options.color {
        reset_cells(f);
    }
    if options.plain {
        ascii_cells(f);
    }
}

fn reset_cells(f: &mut Frame) {
    for cell in &mut f.buffer_mut().content {
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
    }
}

/// Draw the daemon-backed live operator view.
pub fn draw_live(f: &mut Frame, state: &crate::tui::LiveState, options: RenderOptions) {
    let area = f.area();
    f.render_widget(Block::new().bg(BG).fg(TEXT), area);
    if crate::tui::LiveState::is_too_small(area.width, area.height) {
        let mut lines = vec![
            Line::from(tag("POSTQUAY", MINT)),
            compact_status(state),
            Line::from(
                format!(
                    "  Resize to {}x{}+ for the full view",
                    crate::tui::SUPPORTED_WIDTH,
                    crate::tui::SUPPORTED_HEIGHT
                )
                .fg(MUTED),
            ),
            Line::from(
                format!(
                    "  Mutations stay blocked below {}x{}.",
                    crate::tui::SUPPORTED_WIDTH,
                    crate::tui::SUPPORTED_HEIGHT
                )
                .fg(MUTED),
            ),
            Line::from("  Q Detach".fg(MUTED)),
        ];
        if state.update_running
            && let Some(notice) = state.action_notice.as_deref()
        {
            lines.push(Line::from(format!("  {notice}")).fg(GOLD));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
        if !options.color {
            reset_cells(f);
        }
        if options.plain {
            ascii_cells(f);
        }
        return;
    }

    let notice = if let Some(action) = &state.action_notice {
        let color = if state.action_uncertain {
            GOLD
        } else if state.action_error {
            ROSE
        } else {
            MINT
        };
        Line::from(format!("  {action}").fg(color))
    } else if let Some(reason) = &state.stale_reason {
        Line::from(format!("  {reason}").fg(GOLD))
    } else {
        Line::from(format!("  {}", state.notice)).fg(MUTED)
    };
    // An error may end in the link that is needed next, so all of it is shown.
    let notice = Paragraph::new(notice).wrap(Wrap { trim: false });
    let rows =
        (notice.line_count(area.width) as u16).clamp(1, area.height.saturating_sub(14).max(1));

    let [header, status, body, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(10),
        Constraint::Length(2 + rows),
    ])
    .areas(area);
    let head = vec![
        tag("  POSTQUAY LIVE    ", MINT),
        tag("LOCAL DAEMON", SKY),
        "    live operator view".fg(MUTED),
    ];
    f.render_widget(Paragraph::new(Line::from(head)).bg(BAR), header);
    f.render_widget(Paragraph::new(status_line(state)), status);

    let body = body.inner(Margin::new(1, 0));
    if state.view != crate::tui::LiveView::Channels {
        live_view(f, state, body);
    } else if state.snapshot.is_none() {
        f.render_widget(
            Paragraph::new(offline_lines(state))
                .block(card("WAITING".into(), GOLD))
                .wrap(Wrap { trim: false }),
            body,
        );
    } else if area.width < 86 || area.height < 24 {
        // One pane at a time below 86 columns or 24 rows. The default pane is
        // the detail so the selected channel's threads and messages stay
        // readable; Tab switches to the channel list. Selection remains pinned
        // by ID.
        match state.pane {
            crate::tui::Pane::List => live_sidebar(f, state, body),
            crate::tui::Pane::Detail => live_detail(f, state, body),
        }
    } else {
        let sidebar = body.width.clamp(20, 34);
        let [left, right] = Layout::horizontal([Constraint::Length(sidebar), Constraint::Fill(1)])
            .spacing(1)
            .areas(body);
        live_sidebar(f, state, left);
        live_detail(f, state, right);
    }

    let wide_keys = area.width >= 86 && area.height >= 24;
    let (navigation, actions) = if state.view != crate::tui::LiveView::Channels {
        view_keys(state, wide_keys)
    } else if area.width >= 100 {
        (
            "  ↑↓ Channel  ←→ Thread  PgUp/PgDn  Home/End  I Roster  R Refresh  ? Help  , Settings  Q Detach",
            "  N New channel   B Bind workspace   S Start channel   X Stop channel   P Pause   U Resume   C H T J V L Y Z W",
        )
    } else if wide_keys {
        (
            "  ↑↓ Ch   ←→ Th   PgUp/PgDn   I Roster   R Refresh   ? Help   , Settings   Q Detach",
            "  N New   B Bind   S Start   X Stop   P Pause   U Resume   C H T J V L Y Z W",
        )
    } else {
        (
            "  ^v Ch  <> Th  PgUp/Dn  Tab Pane  ? Help  , Settings  Q Detach",
            "  N New  B Bind  S Start  X Stop  P Pause  U Resume",
        )
    };
    let controls = vec![
        Line::from(navigation.fg(MUTED)),
        Line::from(actions.fg(MUTED)),
    ];
    let [bars, below] = Layout::vertical([Constraint::Length(2), Constraint::Fill(1)]).areas(keys);
    f.render_widget(Paragraph::new(controls).bg(BAR), bars);
    f.render_widget(notice.bg(BAR), below);
    if state.show_roster {
        draw_roster(f, state, area);
    }
    if let Some(form) = &state.form {
        draw_form(f, form, area);
    }
    if let Some(form) = &state.coord_form {
        draw_coord_form(f, state, form, area);
    }
    if state.show_help {
        draw_help(f, state, area);
    }
    if !options.color {
        reset_cells(f);
    }
    if options.plain {
        ascii_cells(f);
    }
}

/// The help overlay. It is text, never a bitmap, and lists only key names,
/// word labels and confirmation phrases; no body, subject, name, path or token
/// is ever rendered here.
fn draw_help(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    f.render_widget(Clear, area);
    let view_line = match state.view {
        crate::tui::LiveView::Channels => {
            "Channels: ^ v select   < > thread   Enter detail   Tab pane"
        }
        crate::tui::LiveView::Coordinator => {
            "Coordinator: ^ v member   E request   X release   G grant"
        }
        crate::tui::LiveView::Handover => {
            "Handover: ^ v proposal   A accept   D decline   C cancel"
        }
        crate::tui::LiveView::Transfer => "Transfer: Space select   T target   Enter preview",
        crate::tui::LiveView::Join => "Join: Tab field   Enter preview   Esc cancel",
        crate::tui::LiveView::Departure => "Departure: ^ v successor   Enter preview",
        crate::tui::LiveView::Detach => "Detach: Enter confirm   Esc close",
        crate::tui::LiveView::Lifecycle => "Lifecycle: A archive   O restore   P purge   R re-read",
        crate::tui::LiveView::History => {
            "History: L local S server  F apply  T trim  G policy  C cancel"
        }
        crate::tui::LiveView::Wake => "Wake: D disable   R re-read   Esc close",
        crate::tui::LiveView::Updates => {
            "Updates: U check/update   B rollback   R re-read   Esc close"
        }
    };
    let lines = vec![
        Line::from(tag("POSTQUAY HELP · ? or Esc closes", MINT)),
        Line::from("Global".fg(MUTED)),
        Line::from(" ^ v channel   < > thread   PgUp/PgDn messages".fg(TEXT)),
        Line::from(" Home/End   Tab pane   R re-read   Q detach".fg(TEXT)),
        Line::from(" Ctrl-C restores the terminal and exits 0".fg(TEXT)),
        Line::from("Keys".fg(MUTED)),
        Line::from(" N new   B bind   S start   X stop   P pause   U resume".fg(TEXT)),
        Line::from(" C H T J V L Y Z W open a view   I roster   , Settings".fg(TEXT)),
        Line::from("View".fg(MUTED)),
        Line::from(view_line.fg(TEXT)),
        Line::from("Confirm".fg(MUTED)),
        Line::from(" TRANSFER  JOIN  LEAVE  DETACH  DISABLE  UPDATE  ROLLBACK".fg(TEXT)),
        Line::from(" ACCEPT   DECLINE   CANCEL   POLICY <name> <id8> <days>".fg(TEXT)),
        Line::from(" ARCHIVE <name> <id8>   RESTORE <name> <id8>".fg(TEXT)),
        Line::from(" PURGE <name> <id8>   TRIM <name> <id8> <count>".fg(TEXT)),
        Line::from("Forms: Tab field   Enter submit   Esc cancel".fg(TEXT)),
        Line::from(" ? inside a form is typed literally".fg(TEXT)),
        Line::from("No body, subject, path or token is shown.".fg(MUTED)),
    ];
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Plain)
                .border_style(Style::new().fg(BAR))
                .bg(BG),
        ),
        area,
    );
}

/// A centred window that is as tall as its text needs after wrapping.
fn draw_popup(f: &mut Frame, title: &str, lines: Vec<Line>, width: u16, area: Rect) {
    draw_scrolled_popup(f, title, lines, width, area, 0);
}

/// The same for text that may not fit. Returns how far it can be scrolled.
fn draw_scrolled_popup(
    f: &mut Frame,
    title: &str,
    lines: Vec<Line>,
    width: u16,
    area: Rect,
    scroll: usize,
) -> usize {
    let width = area.width.clamp(1, width);
    let block = card(title.into(), MINT);
    let inside = block.inner(Rect::new(0, 0, width, area.height));
    let frame = area.height.saturating_sub(inside.height);
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let rows = text.line_count(inside.width) as u16;
    let height = rows.saturating_add(frame).min(area.height).max(1);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let hidden = rows.saturating_add(frame).saturating_sub(height);
    let scroll = (scroll as u16).min(hidden);
    f.render_widget(Clear, popup);
    f.render_widget(text.block(block).scroll((scroll, 0)), popup);
    usize::from(hidden)
}

fn draw_roster(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    match state.selected_channel() {
        None => lines.push(Line::from("Select a channel first.".fg(MUTED))),
        Some(channel) if channel.roster.is_empty() && channel.roster_count == 0 => {
            lines.push(Line::from("No agent sessions in this channel.".fg(MUTED)))
        }
        Some(channel) => {
            for row in &channel.roster {
                let status_color = match row.status.as_str() {
                    "active" | "local" => MINT,
                    "stale" | "unknown" => GOLD,
                    _ => ROSE,
                };
                let peer = row.kind == "peer";
                let mut spans = vec![
                    tag(
                        if peer {
                            format!("peer @{}", fit(&row.agent, 27))
                        } else {
                            format!("@{}", fit(&row.agent, 32))
                        },
                        if peer { GOLD } else { SKY },
                    ),
                    format!("  {}@{}", fit(&row.username, 32), fit(&row.hostname, 64)).fg(TEXT),
                    format!("  {} · {}", fit(&row.kind, 12), row.status).fg(status_color),
                ];
                if let Some(tool) = &row.tool {
                    spans.push(format!("  tool {}", fit(tool, 24)).fg(MUTED));
                }
                if let Some(seen) = &row.last_seen {
                    spans.push(format!("  seen {}", fit(seen, 24)).fg(MUTED));
                }
                lines.push(Line::from(spans));
            }
            if channel.roster_count > channel.roster.len() {
                let more = channel.roster_count - channel.roster.len();
                lines.push(Line::from(
                    format!("{more} more: postquay roster --channel NAME").fg(MUTED),
                ));
            }
        }
    }
    // The channel itself shows only the first folder.
    if let Some(channel) = state.selected_channel() {
        lines.push(Line::from(
            format!(
                "Bindings  {}/{}",
                channel.bindings.len(),
                channel.binding_count
            )
            .fg(MUTED),
        ));
        for binding in &channel.bindings {
            lines.push(Line::from(vec![
                tag(format!("  @{}", fit(&binding.agent, 32)), SKY),
                format!("  {}", binding.root).fg(MUTED),
                if binding.enabled { "" } else { "  disabled" }.fg(ROSE),
            ]));
        }
    }
    lines.push(Line::from("Full IDs in JSON".fg(MUTED)));
    let hidden = draw_scrolled_popup(
        f,
        "ROSTER · SESSIONS · ↑↓ scroll · I or Esc close",
        lines,
        92,
        area,
        state.roster_scroll,
    );
    state.roster_rows.set(hidden);
}

fn draw_form(f: &mut Frame, form: &crate::tui::FormState, area: Rect) {
    let bind = form.kind == crate::tui::FormKind::Bind;
    let title = if bind {
        "BIND WORKSPACE"
    } else {
        "NEW CHANNEL"
    };
    let mut lines = Vec::new();
    if bind {
        lines.push(Line::from(vec![
            "Channel  ".fg(MUTED),
            form.channel.clone().unwrap_or_default().fg(TEXT),
        ]));
    }
    let first_label = if bind { "Path" } else { "Name" };
    lines.push(form_field(
        first_label,
        &form.first,
        form.field == crate::tui::FormField::First,
    ));
    lines.push(form_field(
        "Agent",
        &form.second,
        form.field == crate::tui::FormField::Second,
    ));
    if !form.error.is_empty() {
        lines.push(Line::from(form.error.clone().fg(ROSE)));
    }
    lines.push(Line::from("Tab next · Enter submit · Esc cancel".fg(MUTED)));
    draw_popup(f, title, lines, 76, area);
}

fn form_field(label: &str, value: &str, active: bool) -> Line<'static> {
    let mut spans = vec![
        format!("{label}: ").fg(if active { MINT } else { MUTED }),
        crate::tui::sanitize(value, 200).fg(TEXT),
    ];
    if active {
        spans.push("█".fg(MINT));
    }
    Line::from(spans)
}

fn view_keys(state: &crate::tui::LiveState, wide: bool) -> (&'static str, &'static str) {
    if !wide {
        // Everything fits into the narrowest window that is supported.
        let keys = match state.view {
            crate::tui::LiveView::Coordinator => {
                "  ^v Member  E Request  X Release  G Grant  R Read  Esc Close"
            }
            crate::tui::LiveView::Handover => {
                "  A Accept  D Decline  C Cancel  I Receipt  R Read  Esc Close"
            }
            crate::tui::LiveView::Transfer => {
                "  ^v  Space Select  T Target  Enter Preview  R Read  Esc Close"
            }
            crate::tui::LiveView::Departure => {
                "  ^v Successor  Enter Preview  R Read  Esc Close  Q Detach"
            }
            crate::tui::LiveView::Lifecycle => {
                "  A Archive  O Reopen  P Purge  Enter Type  R Read  Esc Close"
            }
            crate::tui::LiveView::History => {
                "  L Here  S Server  F/T Trim  G Policy  C Cancel  R  Esc Close"
            }
            crate::tui::LiveView::Updates => "  U Update  B Rollback  R Read  Esc Close  Q Detach",
            _ => "",
        };
        if !keys.is_empty() {
            return (keys, "");
        }
    }
    match state.view {
        crate::tui::LiveView::Coordinator => (
            "  ↑↓ Member   E Request   X Release   G Grant   R Re-read   Esc Close   Q Detach",
            "  Read-only policy · request/release/grant follow a fresh read",
        ),
        crate::tui::LiveView::Handover => (
            "  ↑↓ Proposal   A Accept   D Decline   C Cancel   I Receipt   R Re-read   Esc Close",
            "  Receipts and uncertain effects are read-only · no acknowledgement here",
        ),
        crate::tui::LiveView::Transfer => (
            "  ↑↓ Item   Space Select   T Target   Enter Preview   R Re-read   Esc Close",
            "  Exact items, revisions and approvals are shown before TRANSFER",
        ),
        crate::tui::LiveView::Join => (
            "  Tab Field   Enter Preview   Esc Close",
            "  The invitation is masked and never rendered",
        ),
        crate::tui::LiveView::Departure => (
            "  ↑↓ Successor   Enter Preview   R Re-read   Esc Close   Q Detach",
            "  LEAVE confirms · the role moves only to an accepted successor",
        ),
        crate::tui::LiveView::Detach => (
            "  Enter Confirm   Esc Close   Q Detach",
            "  Local only · no server call · removes the folders set up here",
        ),
        crate::tui::LiveView::Lifecycle => (
            "  A Archive   O Reopen   P Purge   Enter Confirm   R Re-read   Esc Close",
            "  Every action needs the exact server phrase · no global purge shortcut",
        ),
        crate::tui::LiveView::History => (
            "  L Free here   S Trim server   G Policy   C Cancel job   R Re-run   Esc Close",
            "  F removes the previewed text from this computer · T trims the server",
        ),
        crate::tui::LiveView::Wake => (
            "  ↑↓ Binding   D Disable   R Re-read   Esc Close",
            "  Counts, states and failure classes only · no message content",
        ),
        crate::tui::LiveView::Updates => (
            "  U Check and update   B Rollback   R Re-read   Esc Close   Q Detach",
            "  Operator-initiated only · no background check · typed phrases confirm",
        ),
        crate::tui::LiveView::Channels => ("  ↑↓ Channel   ←→ Thread   R Refresh   Q Detach", ""),
    }
}

fn live_view(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    match state.view {
        crate::tui::LiveView::Coordinator => view_coordinator(f, state, area),
        crate::tui::LiveView::Handover => view_handover(f, state, area),
        crate::tui::LiveView::Transfer => view_transfer(f, state, area),
        crate::tui::LiveView::Join => view_join(f, state, area),
        crate::tui::LiveView::Departure => view_departure(f, state, area),
        crate::tui::LiveView::Detach => view_detach(f, state, area),
        crate::tui::LiveView::Lifecycle => view_lifecycle(f, state, area),
        crate::tui::LiveView::History => view_history(f, state, area),
        crate::tui::LiveView::Wake => view_wake(f, state, area),
        crate::tui::LiveView::Updates => view_updates(f, state, area),
        crate::tui::LiveView::Channels => {}
    }
}

fn view_staleness(state: &crate::tui::LiveState, lines: &mut Vec<Line<'static>>) {
    if state.coord_is_stale() {
        lines.push(Line::from(
            "STALE · re-read with R before changing".fg(GOLD),
        ));
    } else if let Some(coord) = &state.coord {
        lines.push(Line::from(
            format!("Fresh · read {}s ago", coord.fetched_at.elapsed().as_secs()).fg(MUTED),
        ));
    }
}

/// The rows of a long list to draw, so that the selected one is among them. The
/// numbers stay those of the whole list, which is what the keys act on.
fn list_window(selected: usize, len: usize, rows: usize) -> std::ops::Range<usize> {
    let end = (selected + 1).max(rows).min(len);
    end.saturating_sub(rows)..end
}

/// Say which rows of a long list are drawn.
fn list_heading(title: &str, window: &std::ops::Range<usize>, len: usize) -> Line<'static> {
    if window.len() == len {
        return Line::from(title.to_owned().fg(MUTED));
    }
    if window.is_empty() {
        return Line::from(format!("{title}  0 of {len}").fg(MUTED));
    }
    Line::from(format!("{title}  {}-{} of {len}", window.start + 1, window.end).fg(MUTED))
}

/// Draw a view, scrolled just far enough to show its selected line.
fn view_card(
    f: &mut Frame,
    state: &crate::tui::LiveState,
    lines: Vec<Line<'static>>,
    marked: Option<(usize, usize)>,
    title: &str,
    area: Rect,
) {
    let inner = card(title.to_owned(), MINT).inner(area);
    let height = inner.height as usize;
    let wrap = Wrap { trim: false };
    let rows = |lines: &[Line<'static>]| {
        Paragraph::new(lines.to_vec())
            .wrap(wrap)
            .line_count(inner.width.max(1))
    };
    let hidden = rows(&lines).saturating_sub(height);
    let scroll = if state.view_held {
        state.view_scroll.min(hidden)
    } else {
        marked.map_or(0, |(first, last)| {
            rows(&lines[..=last])
                .saturating_sub(height)
                .min(rows(&lines[..first]))
        })
    };
    state.view_rows.set(hidden);
    state.view_at.set(scroll);
    let title = match hidden.saturating_sub(scroll) {
        0 if hidden == 0 => title.to_owned(),
        0 => format!("{title} · PgUp"),
        rows => format!("{title} · PgDn {rows} more rows"),
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(card(title, MINT))
            .wrap(wrap)
            .scroll((scroll.min(u16::MAX.into()) as u16, 0)),
        area,
    );
}

fn view_header(state: &crate::tui::LiveState, lines: &mut Vec<Line<'static>>) -> bool {
    if state.coord_loading {
        lines.push(Line::from("Reading coordination…".fg(MUTED)));
    }
    if let Some(error) = &state.coord_error {
        // A refused preview leaves what was read before it as it is.
        let what = if state.coord.is_some() {
            "Preview"
        } else {
            "Read"
        };
        lines.push(Line::from(format!("{what} failed · {error}").fg(ROSE)));
        if state.coord.is_none() {
            return false;
        }
    }
    match &state.coord {
        Some(coord) => {
            lines.push(Line::from(vec![
                "Channel  ".fg(MUTED),
                fit(&coord.channel, 32).fg(TEXT),
                "   Holder  ".fg(MUTED),
                fit(&coord.holder_label(), 64).fg(if coord.holder_agent_id.is_some() {
                    TEXT
                } else {
                    GOLD
                }),
            ]));
            lines.push(Line::from(vec![
                "Revision  ".fg(MUTED),
                coord.revision.to_string().fg(TEXT),
                "   Lease  ".fg(MUTED),
                coord
                    .lease_fencing
                    .map(|fencing| {
                        format!(
                            "fencing {fencing} · expires {}",
                            coord
                                .lease_expires_at
                                .clone()
                                .unwrap_or_else(|| "—".to_owned())
                        )
                    })
                    .unwrap_or_else(|| "none".to_owned())
                    .fg(TEXT),
                "   Self-request  ".fg(MUTED),
                if coord.self_request == 1 {
                    "allowed".fg(MINT)
                } else {
                    "grant required".fg(GOLD)
                },
            ]));
            true
        }
        None => {
            lines.push(Line::from("No coordination read yet.".fg(MUTED)));
            false
        }
    }
}

fn view_coordinator(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    let mut selected = None;
    let loaded = view_header(state, &mut lines);
    if loaded {
        let coord = state.coord.as_ref().expect("checked");
        let mut permissions = Vec::new();
        if coord.can_request {
            permissions.push("request");
        }
        if coord.can_release {
            permissions.push("release");
        }
        if coord.can_grant {
            permissions.push("grant");
        }
        lines.push(Line::from(vec![
            "Actions  ".fg(MUTED),
            if permissions.is_empty() {
                "none for this agent".fg(GOLD)
            } else {
                permissions.join(" · ").fg(MINT)
            },
        ]));
        let window = list_window(state.selection, coord.eligible.len(), 12);
        lines.push(list_heading(
            "Eligible members",
            &window,
            coord.eligible.len() + coord.omitted.eligible,
        ));
        for index in window {
            let member = &coord.eligible[index];
            let active = index == state.selection;
            let status_color = match member.session_status.as_str() {
                "active" => MINT,
                "stale" | "unknown" => GOLD,
                _ => ROSE,
            };
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(
                    fit(&member.agent_name, 24),
                    if active { MINT } else { TEXT },
                ),
                format!("  {}  ", member.agent_id).fg(MUTED),
                member.session_status.clone().fg(status_color),
                if coord.is_self(&member.agent_id) {
                    "  (you)".fg(SKY)
                } else {
                    "".fg(MUTED)
                },
            ]);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        view_staleness(state, &mut lines);
    }
    view_card(
        f,
        state,
        lines,
        selected.map(|line| (line, line)),
        "C · COORDINATOR",
        area,
    );
}

/// Who would get the work of a proposal.
fn proposal_target(
    coord: &crate::tui::CoordinationView,
    proposal: &crate::tui::ProposalView,
) -> String {
    match &proposal.target_agent_id {
        None => "nobody".to_owned(),
        Some(id) => coord
            .eligible
            .iter()
            .find(|member| &member.agent_id == id)
            .map_or_else(
                || fit(id, 40),
                |member| format!("@{}", fit(&member.agent_name, 32)),
            ),
    }
}

fn view_handover(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    let mut selected = None;
    let loaded = view_header(state, &mut lines);
    if loaded {
        let coord = state.coord.as_ref().expect("checked");
        let window = list_window(state.selection, coord.proposals.len(), 6);
        lines.push(list_heading(
            "Pending proposals",
            &window,
            coord.proposals.len() + coord.omitted.proposals,
        ));
        if coord.proposals.is_empty() {
            lines.push(Line::from("  none".fg(MUTED)));
        }
        for index in window {
            let proposal = &coord.proposals[index];
            let active = index == state.selection;
            let mut spans = vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(fit(&proposal.action, 12), if active { MINT } else { TEXT }),
                format!(
                    "  to {} · {} items{} · state {} · approvals {} · expires {}",
                    proposal_target(coord, proposal),
                    proposal.item_count,
                    if proposal.include_coordinator {
                        " and the coordinator role"
                    } else {
                        ""
                    },
                    fit(&proposal.state, 12),
                    if proposal.approved.is_empty() {
                        "none".to_owned()
                    } else {
                        proposal.approved.join("/")
                    },
                    fit(&proposal.expires_at, 24)
                )
                .fg(MUTED),
            ];
            if proposal.reconcile_required {
                spans.push("  reconcile".fg(GOLD));
            }
            let mut line = Line::from(spans);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        lines.push(Line::from("Notice receipts".fg(MUTED)));
        if coord.receipts.is_empty() {
            lines.push(Line::from("  none".fg(MUTED)));
        }
        for receipt in &coord.receipts {
            lines.push(Line::from(vec![
                "  ".fg(MUTED),
                tag(fit(&receipt.notice, 16), SKY),
                format!("  revision {}  ", receipt.revision).fg(TEXT),
                format!(
                    "delivered {}  acknowledged {}",
                    receipt.delivered_at.as_deref().unwrap_or("—"),
                    receipt.acknowledged_at.as_deref().unwrap_or("—")
                )
                .fg(MUTED),
            ]));
        }
        if coord.omitted.receipts > 0 {
            lines.push(Line::from(
                format!(
                    "  {} more for your agents did not fit",
                    coord.omitted.receipts
                )
                .fg(GOLD),
            ));
        }
        if let Some(receipt) = &state.last_receipt {
            lines.push(Line::from(vec![
                "Last transition  ".fg(MUTED),
                format!(
                    "{} · {} · state {} · revision {}",
                    receipt.operation_id,
                    fit(&receipt.kind, 16),
                    receipt.state.as_deref().unwrap_or("committed"),
                    receipt
                        .revision
                        .map(|revision| revision.to_string())
                        .unwrap_or_else(|| "—".to_owned())
                )
                .fg(TEXT),
            ]));
        } else if let Some((operation_id, kind)) = state
            .pinned_coordination_block()
            .and_then(|block| block.last_transition.clone())
        {
            lines.push(Line::from(vec![
                "Last transition  ".fg(MUTED),
                format!("{operation_id} · {kind} · press I to read the receipt").fg(MUTED),
            ]));
        }
        let effects = coord.uncertain_effects.len();
        lines.push(list_heading(
            "Outstanding uncertain effects (read-only)",
            &(0..effects),
            effects + coord.omitted.uncertain_effects,
        ));
        if coord.uncertain_effects.is_empty() {
            lines.push(Line::from("  none".fg(MUTED)));
        }
        for effect in &coord.uncertain_effects {
            lines.push(Line::from(vec![
                "  ".fg(MUTED),
                tag(fit(&effect.phase, 16), GOLD),
                format!("  effect {}  work {}", effect.effect_id, effect.work_id).fg(MUTED),
            ]));
        }
        view_staleness(state, &mut lines);
    }
    view_card(
        f,
        state,
        lines,
        selected.map(|line| (line, line)),
        "H · HANDOVER",
        area,
    );
}

fn view_transfer(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    let mut selected = None;
    let loaded = view_header(state, &mut lines);
    if loaded {
        let coord = state.coord.as_ref().expect("checked");
        // The keys count the work first, then the duties, then the role.
        let (work, duties) = (coord.assignments.len(), coord.duties.len());
        let window = list_window(state.selection, work + duties + 1, 12);
        lines.push(list_heading(
            "Select items to transfer",
            &window,
            work + duties + 1 + coord.omitted.assignments + coord.omitted.duties,
        ));
        let shown = coord.assignments.iter().enumerate().take(window.end);
        for (index, assignment) in shown.skip(window.start) {
            let chosen = state.transfer_selection.contains(&assignment.work_id);
            let active = index == state.selection;
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(
                    if chosen { "[x] " } else { "[ ] " },
                    if chosen { MINT } else { MUTED },
                ),
                tag(
                    fit(&assignment.work_id, 36),
                    if active { MINT } else { TEXT },
                ),
                format!(
                    "  rev {}  holder {}",
                    assignment.revision,
                    assignment
                        .holder_agent_id
                        .as_deref()
                        .map(|holder| fit(holder, 36))
                        .unwrap_or_else(|| "vacant".to_owned())
                )
                .fg(MUTED),
                if assignment.reconcile_required {
                    "  reconcile".fg(GOLD)
                } else {
                    "".fg(MUTED)
                },
            ]);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        for index in window.start.max(work)..window.end.min(work + duties) {
            let duty = &coord.duties[index - work];
            let chosen = state.transfer_selection.contains(&duty.duty_id);
            let active = index == state.selection;
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(
                    if chosen { "[x] " } else { "[ ] " },
                    if chosen { MINT } else { MUTED },
                ),
                tag(
                    format!("duty {}", fit(&duty.name, 24)),
                    if active { MINT } else { TEXT },
                ),
                format!("  {}  rev {}", duty.duty_id, duty.revision).fg(MUTED),
            ]);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        if window.end > work + duties {
            let role_selected = state.transfer_selection.contains("coordinator");
            let active = state.selection == work + duties;
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(
                    if role_selected { "[x] " } else { "[ ] " },
                    if role_selected { MINT } else { MUTED },
                ),
                "coordinator role".fg(if active { MINT } else { TEXT }),
            ]);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        let targets = state.transfer_targets();
        let omitted_eligible = state.coord.as_ref().map_or(0, |c| c.omitted.eligible);
        if let Some(target) = targets.get(state.transfer_target) {
            let omitted_note = if omitted_eligible > 0 {
                format!(" (+{omitted_eligible} omitted)")
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                "Target  ".fg(MUTED),
                format!("@{} ({})", fit(&target.agent_name, 24), target.agent_id).fg(TEXT),
                format!(
                    "   {} of {}{} · T cycles",
                    state.transfer_target + 1,
                    targets.len(),
                    omitted_note
                )
                .fg(MUTED),
            ]));
        } else {
            lines.push(Line::from(
                "No other eligible member for a transfer.".fg(GOLD),
            ));
        }
        if let Some(preview) = &state.preview {
            lines.push(Line::from(vec![
                "Preview  ".fg(MUTED),
                format!(
                    "{} · {} · expires {}",
                    fit(&preview.action, 12),
                    preview.preview_id,
                    fit(&preview.expires_at, 24)
                )
                .fg(TEXT),
            ]));
            let shown_items = preview.items.len().min(8);
            for item in preview.items.iter().take(8) {
                lines.push(Line::from(vec![
                    "  ".fg(MUTED),
                    format!(
                        "{} {} · rev {} · holder {}",
                        fit(&item.kind, 12),
                        item.id,
                        item.revision,
                        item.current_holder_agent_id.as_deref().unwrap_or("vacant")
                    )
                    .fg(MUTED),
                ]));
            }
            if preview.item_count > shown_items {
                lines.push(Line::from(
                    format!(
                        "  +{} more of {} items",
                        preview.item_count - shown_items,
                        preview.item_count
                    )
                    .fg(MUTED),
                ));
            }
            if !preview.unassigned.is_empty() {
                lines.push(Line::from(
                    format!("Will be unassigned: {}", preview.unassigned.join(", ")).fg(GOLD),
                ));
            }
            if let Some(disposition) = &preview.coordinator_disposition {
                lines.push(Line::from(
                    format!("Coordinator disposition: {disposition}").fg(TEXT),
                ));
            }
            for warning in &preview.warnings {
                lines.push(Line::from(format!("Warning · {warning}").fg(GOLD)));
            }
            lines.push(Line::from(
                "Enter opened the confirmation · type TRANSFER there".fg(MUTED),
            ));
        }
        view_staleness(state, &mut lines);
    }
    // In the frame, where a long list cannot push it away.
    let targets = state.transfer_targets();
    let title = match targets.get(state.transfer_target) {
        Some(target) if loaded => format!(
            "T · TRANSFER to @{} ({} of {})",
            fit(&target.agent_name, 24),
            state.transfer_target + 1,
            targets.len()
        ),
        _ => "T · TRANSFER".to_owned(),
    };
    view_card(
        f,
        state,
        lines,
        selected.map(|line| (line, line)),
        &title,
        area,
    );
}

fn view_join(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    if let Some(preview) = &state.join_preview {
        lines.push(Line::from(vec![
            "Origin  ".fg(MUTED),
            fit(&preview.origin, 96).fg(TEXT),
        ]));
        lines.push(Line::from(vec![
            "Organisation  ".fg(MUTED),
            fit(&preview.organisation, 48).fg(TEXT),
            "   Channel  ".fg(MUTED),
            fit(&preview.channel, 48).fg(TEXT),
        ]));
        lines.push(Line::from(vec![
            "Offered agent  ".fg(MUTED),
            fit(&preview.offered_agent, 32).fg(TEXT),
            "   Inviter  ".fg(MUTED),
            fit(&preview.inviter, 64).fg(TEXT),
        ]));
        lines.push(Line::from(vec![
            "History  ".fg(MUTED),
            fit(&preview.history, 16).fg(TEXT),
            "   Expires  ".fg(MUTED),
            fit(&preview.expires_at, 24).fg(TEXT),
        ]));
        if state.coord_form.is_some() {
            lines.push(Line::from(
                "Enter opened the confirmation · type JOIN there".fg(MUTED),
            ));
        }
    } else if state.pending_join.is_some() {
        lines.push(Line::from("Looking up the invitation…".fg(MUTED)));
    } else if let Some(error) = &state.coord_error {
        lines.push(Line::from(format!("Preview failed · {error}").fg(ROSE)));
    } else {
        lines.push(Line::from(
            "Paste an invitation · it stays masked and is never logged.".fg(MUTED),
        ));
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(card("J · JOIN".into(), MINT))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn view_departure(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    let mut selected = None;
    let loaded = view_header(state, &mut lines);
    if let Some(preview) = &state.departure {
        lines.push(Line::from(vec![
            "Preview  ".fg(MUTED),
            format!(
                "{} · expires {}",
                preview.preview_id,
                fit(&preview.expires_at, 24)
            )
            .fg(TEXT),
        ]));
        if let Some(agent_id) = &preview.agent_id {
            lines.push(Line::from(vec![
                "Leaves  ".fg(MUTED),
                state.agent_label(agent_id).fg(TEXT),
            ]));
        }
        lines.push(Line::from(vec![
            "Responsibilities  ".fg(MUTED),
            format!("{} items", preview.item_count).fg(TEXT),
            "   Will be unassigned  ".fg(MUTED),
            preview
                .unassigned_count
                .to_string()
                .fg(if preview.unassigned.is_empty() {
                    TEXT
                } else {
                    GOLD
                }),
        ]));
        let shown_items = preview.items.len().min(8);
        for item in preview.items.iter().take(8) {
            lines.push(Line::from(vec![
                "  ".fg(MUTED),
                format!(
                    "{} {} · rev {}",
                    fit(&item.kind, 12),
                    item.id,
                    item.revision
                )
                .fg(MUTED),
            ]));
        }
        if preview.item_count > shown_items {
            lines.push(Line::from(
                format!(
                    "  +{} more of {} items",
                    preview.item_count - shown_items,
                    preview.item_count
                )
                .fg(MUTED),
            ));
        }
        lines.push(Line::from(vec![
            "Coordinator  ".fg(MUTED),
            preview
                .coordinator_disposition
                .clone()
                .unwrap_or_else(|| "vacant".to_owned())
                .fg(
                    if preview.coordinator_disposition.as_deref() == Some("transfer") {
                        MINT
                    } else {
                        GOLD
                    },
                ),
            "   Successor  ".fg(MUTED),
            preview
                .successor_agent_id
                .clone()
                .unwrap_or_else(|| "none".to_owned())
                .fg(TEXT),
        ]));
        for warning in &preview.warnings {
            lines.push(Line::from(format!("Warning · {warning}").fg(GOLD)));
        }
        if state.coord_form.is_some() {
            lines.push(Line::from(
                "Type LEAVE in the confirmation · the role moves only to an accepted successor"
                    .fg(MUTED),
            ));
        }
    } else if loaded {
        let targets = state.transfer_targets();
        let omitted_eligible = state.coord.as_ref().map_or(0, |c| c.omitted.eligible);
        let window = list_window(state.selection.saturating_sub(1), targets.len(), 12);
        lines.push(list_heading(
            "Who takes over your work",
            &window,
            targets.len() + omitted_eligible,
        ));
        let nobody = state.selection == 0;
        let mut line = Line::from(vec![
            tag(if nobody { "› " } else { "  " }, MINT),
            tag("No successor".to_owned(), if nobody { MINT } else { TEXT }),
        ]);
        if nobody {
            line = line.bg(ACTIVE);
        }
        lines.push(line);
        for index in window {
            let member = &targets[index];
            let active = index + 1 == state.selection;
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(
                    fit(&member.agent_name, 24),
                    if active { MINT } else { TEXT },
                ),
                format!("  {}  ", member.agent_id).fg(MUTED),
                member.session_status.clone().fg(MUTED),
            ]);
            if active {
                line = line.bg(ACTIVE);
                selected = Some(lines.len());
            }
            lines.push(line);
        }
        lines.push(Line::from(
            "Enter previews the departure · R re-reads".fg(MUTED),
        ));
    }
    view_staleness(state, &mut lines);
    view_card(
        f,
        state,
        lines,
        selected.map(|line| (line, line)),
        "V · DEPARTURE",
        area,
    );
}

fn view_detach(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    match &state.detach {
        Some(detach) => {
            lines.push(Line::from(vec![
                "Channel  ".fg(MUTED),
                format!("# {}", fit(&detach.channel, 32)).fg(TEXT),
                format!("   {}", detach.channel_id).fg(MUTED),
            ]));
            lines.push(Line::from(vec![
                "Local state  ".fg(MUTED),
                format!(
                    "{} queued · {} uncertain · {} held · {} spool bytes",
                    detach.queued, detach.uncertain, detach.held, detach.spool_bytes
                )
                .fg(if detach.queued + detach.uncertain + detach.held > 0 {
                    GOLD
                } else {
                    TEXT
                }),
            ]));
            lines.push(Line::from(
                "Type DETACH to remove the folders set up here · no server call.".fg(MUTED),
            ));
        }
        None => lines.push(Line::from("Select a channel first.".fg(MUTED))),
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(card("L · DETACH".into(), MINT))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn view_lifecycle(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        tag("Y · LIFECYCLE", MINT),
        "   ".into(),
        match &state.lifecycle {
            Some(status) => format!("# {}", fit(&status.channel, 32)).fg(TEXT),
            None => "no read yet".fg(MUTED),
        },
    ]));
    if state.lifecycle_is_stale() {
        lines.push(Line::from(
            "STALE · press R to re-read before changing".fg(GOLD),
        ));
    } else if let Some(status) = &state.lifecycle {
        lines.push(Line::from(
            format!(
                "Fresh · read {}s ago",
                status.fetched_at.elapsed().as_secs()
            )
            .fg(MUTED),
        ));
    }
    if state.lifecycle_loading {
        lines.push(Line::from("Reading lifecycle…".fg(MUTED)));
    }
    if let Some(error) = &state.lifecycle_error {
        lines.push(Line::from(format!("Read failed · {error}").fg(ROSE)));
    }
    let general = lines.len();
    match &state.lifecycle {
        Some(status) => {
            lines.push(Line::from(vec![
                "Phase  ".fg(MUTED),
                fit(&status.phase, 12).fg(TEXT),
                "   Generation  ".fg(MUTED),
                status.generation.to_string().fg(TEXT),
                "   Preview rev  ".fg(MUTED),
                status.preview_revision.to_string().fg(TEXT),
            ]));
            lines.push(Line::from(vec![
                "Archived  ".fg(MUTED),
                status
                    .archived_at
                    .clone()
                    .unwrap_or_else(|| "—".to_owned())
                    .fg(TEXT),
                "   Restore deadline  ".fg(MUTED),
                status
                    .restore_deadline
                    .clone()
                    .unwrap_or_else(|| "—".to_owned())
                    .fg(TEXT),
            ]));
            lines.push(Line::from(vec![
                "Coordinator  ".fg(MUTED),
                status
                    .coordinator_holder_id
                    .clone()
                    .unwrap_or_else(|| "vacant".to_owned())
                    .fg(if status.coordinator_holder_id.is_some() {
                        TEXT
                    } else {
                        GOLD
                    }),
                "   Revision  ".fg(MUTED),
                status.coordinator_revision.to_string().fg(TEXT),
            ]));
            lines.push(Line::from(vec![
                "Devices  ".fg(MUTED),
                status.devices.len().to_string().fg(TEXT),
                "   Unconfirmed  ".fg(MUTED),
                status
                    .unconfirmed_devices
                    .to_string()
                    .fg(if status.unconfirmed_devices > 0 {
                        GOLD
                    } else {
                        TEXT
                    }),
                "   Pending invitations  ".fg(MUTED),
                status.pending_invitations.to_string().fg(TEXT),
            ]));
            for device in status.devices.iter().take(4) {
                lines.push(Line::from(
                    format!(
                        "  {} · last seen {} · {}",
                        fit(&device.device_id, 40),
                        fit(&device.last_seen_at, 20),
                        if device.unconfirmed {
                            "unconfirmed"
                        } else {
                            "confirmed"
                        }
                    )
                    .fg(if device.unconfirmed { GOLD } else { MUTED }),
                ));
            }
            lines.push(Line::from(vec![
                "Local  ".fg(MUTED),
                format!(
                    "{} queued · {} uncertain · {} held · spool {}",
                    status.local.queued,
                    status.local.uncertain,
                    status.local.held,
                    size_label(status.local.spool_bytes)
                )
                .fg(
                    if status.local.queued + status.local.uncertain + status.local.held > 0 {
                        GOLD
                    } else {
                        TEXT
                    },
                ),
                if status.local.barriers.is_empty() {
                    "   barrier —".to_owned().fg(MUTED)
                } else {
                    format!("   barrier {}", status.local.barriers.join(",")).fg(GOLD)
                },
            ]));
            if let Some(audit) = &status.last_audit_action {
                lines.push(Line::from(
                    format!(
                        "Last audit  {} · {}",
                        fit(audit, 16),
                        status
                            .last_audit_at
                            .clone()
                            .unwrap_or_else(|| "—".to_owned())
                    )
                    .fg(MUTED),
                ));
            }
            if let Some(job) = &status.purge_job {
                lines.push(Line::from(vec![
                    "Purge job  ".fg(MUTED),
                    format!(
                        "{} · {} · {}{}",
                        fit(&job.job_id, 36),
                        fit(&job.phase, 12),
                        job.outcome.clone().unwrap_or_else(|| "—".to_owned()),
                        job.error_class
                            .as_ref()
                            .map(|class| format!(" · {class}"))
                            .unwrap_or_default()
                    )
                    .fg(TEXT),
                ]));
            }
            if let Some(residual) = &status.residual {
                let opt_num = |value: Option<i64>| {
                    value
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "unknown".to_owned())
                };
                let opt_bytes = |value: Option<i64>| {
                    value
                        .map(|n| format!("{n} B"))
                        .unwrap_or_else(|| "unknown".to_owned())
                };
                lines.push(Line::from(
                    format!(
                        "Residual  live {} · staged {} · files {} · sqlite free {} · WAL {} · snapshots {} · off-host {}",
                        opt_num(residual.live_rows),
                        opt_bytes(residual.staged_bytes),
                        opt_num(residual.payload_files),
                        opt_num(residual.sqlite_free_pages),
                        opt_bytes(residual.wal_bytes),
                        residual.snapshots,
                        residual.off_host_backups
                    )
                    .fg(MUTED),
                ));
            }
        }
        None => lines.push(Line::from("No lifecycle read yet · R reads it.".fg(MUTED))),
    }

    let preview_at = lines.len();
    if let Some(preview) = &state.lifecycle_preview {
        lines.push(Line::from(vec![
            "Preview  ".fg(MUTED),
            format!(
                "{} · ticket {} · expires {} · preview rev {}",
                fit(&preview.action, 10),
                fit(&preview.ticket_id, 36),
                fit(&preview.expires_at, 20),
                preview.preview_revision
            )
            .fg(TEXT),
        ]));
        lines.push(Line::from(vec![
            "Phrase  ".fg(MUTED),
            preview.phrase.clone().fg(MINT),
        ]));
        let impact = &preview.impact;
        lines.push(Line::from(
            format!(
                "Impact  {} participants · {} agents · {} messages · {} B · {} uploads · {} claims · {} leases · {} invites",
                impact.participants,
                impact.agents,
                impact.messages,
                impact.bytes,
                impact.uploads_in_progress,
                impact.active_claims,
                impact.active_leases,
                impact.pending_invitations
            )
            .fg(MUTED),
        ));
        lines.push(Line::from(
            format!(
                "Devices  {} · unconfirmed {} · earliest purge {} · retention {} · legal hold {} · second approver {}",
                impact.devices.len(),
                impact.unconfirmed(),
                impact
                    .earliest_purge_at
                    .clone()
                    .unwrap_or_else(|| "—".to_owned()),
                impact
                    .retention_until
                    .clone()
                    .unwrap_or_else(|| "—".to_owned()),
                if impact.legal_hold { "on" } else { "off" },
                if impact.second_approver_required {
                    "required"
                } else {
                    "off"
                }
            )
            .fg(MUTED),
        ));
        lines.push(Line::from(
            format!(
                "Backup  {} · open streams {}",
                if impact.backup_expiry_known {
                    impact
                        .backup_expiry
                        .clone()
                        .unwrap_or_else(|| "none".to_owned())
                } else {
                    "unknown".to_owned()
                },
                impact.open_streams
            )
            .fg(MUTED),
        ));
        lines.push(Line::from(
            "Enter opens the phrase form · the phrase is never auto-filled.".fg(MUTED),
        ));
    }

    // What is about to be confirmed comes before what can be read any time.
    lines[general..].rotate_left(preview_at - general);

    if let Some(job) = &state.lifecycle_job {
        lines.push(Line::from(vec![
            "Job  ".fg(MUTED),
            format!(
                "{} · {} · waiting on {} · held backups {} · streams {}{}",
                fit(&job.job_id, 36),
                fit(&job.phase, 12),
                job.waiting_on.clone().unwrap_or_else(|| "—".to_owned()),
                job.held_backups,
                job.open_streams,
                job.error_class
                    .as_ref()
                    .map(|class| format!(" · {class}"))
                    .unwrap_or_default()
            )
            .fg(TEXT),
        ]));
        let report = &job.report;
        let opt_num = |value: Option<i64>| {
            value
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        };
        let opt_bytes = |value: Option<i64>| {
            value
                .map(|n| format!("{n} B"))
                .unwrap_or_else(|| "unknown".to_owned())
        };
        lines.push(Line::from(
            format!(
                "Report  live {} · staged {} · payload {} · handles {} · backups {} · sqlite free {} · WAL {} · snapshots {} · off-host {}",
                opt_num(report.live_rows),
                opt_bytes(report.staged_bytes),
                opt_num(report.payload_files),
                opt_num(report.open_file_handles),
                opt_num(report.held_backups),
                opt_num(report.sqlite_free_pages),
                opt_bytes(report.wal_bytes),
                report.snapshots,
                report.off_host_backups
            )
            .fg(MUTED),
        ));
    } else if let Some(error) = &state.lifecycle_job_error {
        lines.push(Line::from(format!("Job read failed · {error}").fg(ROSE)));
    }

    draw_scrolled_view(f, state, "Y · LIFECYCLE", lines, area);
}

/// A view whose text may be longer than the window. The title says so.
fn draw_scrolled_view(
    f: &mut Frame,
    state: &crate::tui::LiveState,
    title: &str,
    lines: Vec<Line>,
    area: Rect,
) {
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let inside = card(title.into(), MINT).inner(area);
    let hidden = text
        .line_count(inside.width)
        .saturating_sub(inside.height.into());
    state.view_rows.set(hidden);
    let scroll = state.view_scroll.min(hidden);
    let title = match hidden - scroll {
        0 if hidden == 0 => title.to_owned(),
        0 => format!("{title} · ↑↓ end"),
        rows => format!("{title} · ↑↓ {rows} more rows"),
    };
    let scroll = scroll.min(u16::MAX.into()) as u16;
    f.render_widget(text.block(card(title, MINT)).scroll((scroll, 0)), area);
}

fn view_history(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        tag("Z · HISTORY", MINT),
        "   ".into(),
        match &state.history {
            Some(preview) => format!("# {}", fit(&preview.channel, 32)).fg(TEXT),
            None => "no preview yet".fg(MUTED),
        },
        "   ".into(),
        format!(
            "{} · {}",
            fit(&state.history_scope, 8),
            if state.history_scope == "server" {
                "Trim server history"
            } else {
                "Free space here"
            }
        )
        .fg(MUTED),
    ]));
    if state.history_loading {
        lines.push(Line::from("Reading retention preview…".fg(MUTED)));
    }
    if let Some(error) = &state.history_error {
        lines.push(Line::from(format!("Preview failed · {error}").fg(ROSE)));
    }
    if let Some(error) = &state.history_policy_error {
        lines.push(Line::from(format!("Policy failed · {error}").fg(ROSE)));
    }
    if let Some(trim) = state.waiting_trim() {
        lines.push(Line::from(
            format!("Approve the trim, then press T: {}", trim.url).fg(GOLD),
        ));
    }
    if state.history_is_stale() {
        lines.push(Line::from(
            "STALE · press R to re-read before trimming, editing a policy or cancelling.".fg(GOLD),
        ));
    }
    let policy_at = lines.len();
    if state.history_policy_loading {
        lines.push(Line::from("Reading retention policy…".fg(MUTED)));
    }
    if let Some(policy) = &state.history_policy {
        let interval = match policy.interval_seconds {
            86_400 => "daily",
            604_800 => "weekly",
            0 => "off",
            _ => "custom",
        };
        lines.push(Line::from(vec![
            "Policy  ".fg(MUTED),
            format!(
                "{} · {} · older than {} · {} · max {} threads · {}",
                policy.scope,
                if policy.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                crate::retention::age_text(policy.older_than_seconds),
                interval,
                policy.max_batch_threads,
                size_label(policy.max_batch_bytes.max(0) as u64)
            )
            .fg(if policy.enabled { MINT } else { TEXT }),
        ]));
        lines.push(Line::from(vec![
            "Schedule  ".fg(MUTED),
            format!(
                "granted {} · expires {} · next due {} · last run {} · outcome {}",
                policy.granted_at.clone().unwrap_or_else(|| "—".to_owned()),
                policy.expires_at.clone().unwrap_or_else(|| "—".to_owned()),
                policy.next_due_at.clone().unwrap_or_else(|| "—".to_owned()),
                policy.last_run_at.clone().unwrap_or_else(|| "—".to_owned()),
                policy
                    .last_outcome
                    .clone()
                    .unwrap_or_else(|| "—".to_owned()),
            )
            .fg(TEXT),
        ]));
        if let Some(reason) = &policy.pause_reason {
            lines.push(Line::from(format!("Paused · {reason}").fg(GOLD)));
        }
        if let Some(revoked) = &policy.revoked_at {
            lines.push(Line::from(format!("Revoked · {revoked}").fg(GOLD)));
        }
        lines.push(Line::from(vec![
            "Estimate  ".fg(MUTED),
            format!(
                "{} threads · {} messages · {} attachments · {}",
                policy.estimate_threads,
                policy.estimate_messages,
                policy.estimate_attachments,
                size_label(policy.estimate_bytes)
            )
            .fg(TEXT),
            "   Last job  ".fg(MUTED),
            policy
                .last_job_id
                .clone()
                .or_else(|| policy.last_trim_id.clone())
                .unwrap_or_else(|| "—".to_owned())
                .fg(TEXT),
        ]));
        if let Some(report) = &policy.last_report {
            let number = |keys: &[&str]| {
                keys.iter()
                    .find_map(|key| report.get(*key).and_then(|value| value.as_i64()))
            };
            let threads = number(&["retired_threads"])
                .or_else(|| {
                    report
                        .pointer("/committed/threads")
                        .and_then(|v| v.as_i64())
                })
                .or_else(|| number(&["threads"]));
            let messages = number(&["retired_messages"])
                .or_else(|| {
                    report
                        .pointer("/committed/messages")
                        .and_then(|v| v.as_i64())
                })
                .or_else(|| number(&["messages"]));
            let bytes = number(&["bytes_reclaimed"])
                .or_else(|| report.pointer("/committed/bytes").and_then(|v| v.as_i64()))
                .or_else(|| number(&["bytes"]));
            let live = number(&["live_rows"]);
            if threads.is_some() || messages.is_some() || bytes.is_some() || live.is_some() {
                lines.push(
                    Line::from(format!(
                        "Last report · {} threads · {} messages · {} · live rows {}",
                        threads.unwrap_or(0),
                        messages.unwrap_or(0),
                        size_label(bytes.unwrap_or(0).max(0) as u64),
                        live.unwrap_or(0),
                    ))
                    .fg(TEXT),
                );
            }
        }
    } else {
        lines.push(Line::from(
            "S or L chooses the server or this computer · G edits its policy · C cancels a running job."
                .fg(MUTED),
        ));
    }
    let preview_at = lines.len();
    match &state.history {
        Some(preview) => {
            lines.push(Line::from(vec![
                "Cutoff  ".fg(MUTED),
                fit(&preview.cutoff, 20).fg(TEXT),
                "   Local  ".fg(MUTED),
                preview
                    .cutoff_local
                    .clone()
                    .unwrap_or_else(|| "—".to_owned())
                    .fg(TEXT),
                "   High-water  ".fg(MUTED),
                preview.high_water_seq.to_string().fg(TEXT),
                "   Revision  ".fg(MUTED),
                preview.retention_revision.to_string().fg(TEXT),
            ]));
            lines.push(Line::from(vec![
                "Candidates  ".fg(MUTED),
                format!(
                    "{} threads · {} messages · {} attachments · {}",
                    preview.threads,
                    preview.messages,
                    preview.attachments,
                    size_label(preview.bytes)
                )
                .fg(if preview.empty { MUTED } else { TEXT }),
                "   Delay  ".fg(MUTED),
                format!("~{}s", preview.estimated_delay_seconds).fg(MUTED),
            ]));
            lines.push(Line::from(vec![
                "Barriers  ".fg(MUTED),
                format!(
                    "legal hold {} · held backups {} · backup expiry {}",
                    if preview.legal_hold { "on" } else { "off" },
                    preview.held_backups,
                    if preview.backup_expiry_known {
                        "known"
                    } else {
                        "unknown"
                    }
                )
                .fg(if preview.legal_hold { GOLD } else { MUTED }),
            ]));
            let active: Vec<String> = preview
                .reasons
                .iter()
                .filter(|(_, count)| *count > 0)
                .map(|(reason, count)| format!("{reason} {count}"))
                .collect();
            lines.push(Line::from(vec![
                "Reasons  ".fg(MUTED),
                if active.is_empty() {
                    "—".to_owned().fg(MUTED)
                } else {
                    active.join(" · ").fg(GOLD)
                },
            ]));
            let unconfirmed = preview
                .devices
                .iter()
                .filter(|device| device.unconfirmed)
                .count();
            lines.push(Line::from(vec![
                "Devices  ".fg(MUTED),
                preview.devices.len().to_string().fg(TEXT),
                "   Unconfirmed  ".fg(MUTED),
                unconfirmed
                    .to_string()
                    .fg(if unconfirmed > 0 { GOLD } else { TEXT }),
            ]));
            for device in preview.devices.iter().take(4) {
                lines.push(Line::from(
                    format!(
                        "  {} · last seen {} · {}",
                        fit(&device.device_id, 40),
                        fit(&device.last_seen_at, 20),
                        if device.unconfirmed {
                            "unconfirmed"
                        } else {
                            "confirmed"
                        }
                    )
                    .fg(if device.unconfirmed { GOLD } else { MUTED }),
                ));
            }
            lines.push(Line::from(vec![
                "Local  ".fg(MUTED),
                format!(
                    "{} queued · {} uncertain · {} held · spool {}",
                    preview.local.queued,
                    preview.local.uncertain,
                    preview.local.held,
                    size_label(preview.local.spool_bytes)
                )
                .fg(
                    if preview.local.queued + preview.local.uncertain + preview.local.held > 0 {
                        GOLD
                    } else {
                        TEXT
                    },
                ),
                if preview.local.barriers.is_empty() {
                    "   barrier —".to_owned().fg(MUTED)
                } else {
                    format!("   barrier {}", preview.local.barriers.join(",")).fg(GOLD)
                },
            ]));
            if preview.empty {
                lines.push(Line::from(
                    "Empty · no eligible thread · no ticket · nothing to trim.".fg(MUTED),
                ));
            } else if let Some(ticket) = &preview.preview_id {
                lines.push(Line::from(vec![
                    "Ticket  ".fg(MUTED),
                    fit(ticket, 36).fg(TEXT),
                    "   Expires  ".fg(MUTED),
                    preview
                        .expires_at
                        .clone()
                        .unwrap_or_else(|| "—".to_owned())
                        .fg(TEXT),
                ]));
                if let Some(phrase) = &preview.phrase {
                    lines.push(Line::from(vec![
                        "Phrase  ".fg(MUTED),
                        phrase.clone().fg(MINT),
                    ]));
                }
            }
            if let Some(applied) = &state.history_apply_result {
                lines.push(Line::from(vec![
                    "Applied  ".fg(MUTED),
                    format!(
                        "{} · {} threads · {} messages · {} attachments · {} files · {}",
                        applied.state,
                        applied.threads,
                        applied.messages,
                        applied.attachments,
                        applied.files,
                        size_label(applied.bytes)
                    )
                    .fg(if applied.state == "completed" {
                        MINT
                    } else {
                        MUTED
                    }),
                ]));
                lines.push(Line::from(vec![
                    "Cache  ".fg(MUTED),
                    format!(
                        "{} remaining · {} free pages · {} WAL",
                        size_label(applied.cache_bytes_remaining),
                        applied.sqlite_free_pages,
                        size_label(applied.wal_bytes as u64)
                    )
                    .fg(TEXT),
                ]));
            }
            lines.push(Line::from(
                "F previews local and applies it · T previews server and applies the TRIM phrase · no body, subject, name, label, path or token is shown."
                    .fg(MUTED),
            ));
        }
        None => lines.push(Line::from(
            "No retention preview yet · L previews local free space · F previews and applies it · S previews server trimming."
                .fg(MUTED),
        )),
    }

    lines[policy_at..].rotate_left(preview_at - policy_at);
    draw_scrolled_view(f, state, "Z · HISTORY", lines, area);
}

/// The content-free wake activity view (F-051). It renders IDs, state words,
/// counts, bounds and failure classes from the snapshot's bounded block and
/// never a launcher path, a body, a subject or a label.
fn view_updates(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(tag("SETTINGS · UPDATES", MINT)));
    match &state.update_status {
        Some(status) => {
            if status.managed {
                lines.push(Line::from(
                    format!(
                        "Installed release: {} (release_seq {})",
                        status.current_release.as_deref().unwrap_or("unknown"),
                        status.current_seq.unwrap_or(0)
                    )
                    .fg(TEXT),
                ));
                lines.push(Line::from(
                    format!(
                        "Previous release: {} · rollback {}",
                        status.previous_release.as_deref().unwrap_or("none"),
                        if status.rollback_available {
                            "available"
                        } else {
                            "unavailable"
                        }
                    )
                    .fg(TEXT),
                ));
            } else {
                lines.push(Line::from(
                    "Unmanaged source build · install with packaging/install.sh first".fg(GOLD),
                ));
            }
            lines.push(Line::from(
                format!(
                    "Pending phase: {} · last outcome: {}",
                    status.pending_phase.as_deref().unwrap_or("none"),
                    status.last_outcome.as_deref().unwrap_or("none")
                )
                .fg(TEXT),
            ));
            lines.push(Line::from(
                format!(
                    "Queued {} · held {} · schema {}",
                    status.queued,
                    status.held,
                    status.schema_version.unwrap_or(0)
                )
                .fg(MUTED),
            ));
        }
        None if state.update_loading => {
            lines.push(Line::from("Reading local update state…".fg(MUTED)));
        }
        None => lines.push(Line::from(
            "No update state read yet · R reads it.".fg(MUTED),
        )),
    }
    if let Some(check) = &state.update_check {
        lines.push(Line::from(
            format!(
                "Available: {} for {} (release_seq {}) · {} · expires {}",
                check.available_version,
                check.target,
                check.available_seq,
                if check.current {
                    "current"
                } else if check.downgrade {
                    "older release · needs --allow-downgrade"
                } else if check.replay {
                    "replayed sequence"
                } else {
                    "compatible"
                },
                check.expires_at
            )
            .fg(SKY),
        ));
        if !check.notes.is_empty() {
            lines.push(Line::from(format!("Notes: {}", check.notes).fg(MUTED)));
        }
    } else if state.update_status.as_ref().is_some_and(|s| s.managed) {
        lines.push(Line::from(
            "Press U for an explicit check; no background check runs.".fg(MUTED),
        ));
    }
    if let Some(preview) = &state.update_preview {
        lines.push(Line::from(
            format!(
                "Rollback preview: {} -> {} · schema {} · queued {} · held {}",
                preview.current_version,
                preview.previous_version,
                preview.schema_version,
                preview.queued,
                preview.held
            )
            .fg(SKY),
        ));
        if preview.newer_writes {
            lines.push(Line::from(
                "Newer journal writes exist · rollback is refused with recovery steps.".fg(ROSE),
            ));
        }
    }
    if let Some(error) = &state.update_error {
        lines.push(Line::from(error.clone().fg(ROSE)));
    }
    if state.update_loading {
        lines.push(Line::from("Working…".fg(GOLD)));
    }
    lines.push(Line::from(
        "No release host is contacted unless you press U.".fg(MUTED),
    ));
    view_card(f, state, lines, None, "Updates", area);
}

fn view_wake(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut chosen = None;
    let channel = state.pinned_wake_channel();
    let title_name = channel
        .map(|channel| fit(&channel.name, 32))
        .or_else(|| state.wake_target.as_ref().map(|(_, name, _)| fit(name, 32)))
        .unwrap_or_else(|| "no channel".to_owned());
    lines.push(Line::from(vec![
        tag("W · WAKE", MINT),
        "   ".into(),
        title_name.fg(TEXT),
        "   ".into(),
        "local notification by default · host wake is opt-in".fg(MUTED),
    ]));
    let Some(channel) = channel else {
        let missing = if state.wake_target.is_some() {
            "The pinned channel is no longer in the snapshot · press Esc to return."
        } else {
            "Select a channel first."
        };
        lines.push(Line::from(missing.fg(MUTED)));
        f.render_widget(
            Paragraph::new(lines)
                .block(card("W · WAKE".into(), MINT))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };
    match channel.wake.as_ref() {
        None => lines.push(Line::from(
            "Wake block unavailable · press R to re-read the snapshot.".fg(GOLD),
        )),
        Some(block) if block.bindings.is_empty() => lines.push(Line::from(
            "No bindings · nothing can be addressed on this channel.".fg(MUTED),
        )),
        Some(block) => {
            lines.push(Line::from(
                format!(
                    "{} bindings{}{}",
                    block.bindings.len(),
                    if block.truncated { " · truncated" } else { "" },
                    if block.truncated {
                        " · only the first ten are shown"
                    } else {
                        ""
                    }
                )
                .fg(MUTED),
            ));
            for (index, binding) in block.bindings.iter().enumerate() {
                let selected = index == state.selection;
                if selected {
                    chosen = Some((lines.len(), lines.len()));
                }
                let marker = if selected { "▸ " } else { "  " };
                let mode = match (&binding.mode[..], &binding.host) {
                    ("host", Some(host)) => format!("host:{host}"),
                    _ => "local".to_owned(),
                };
                lines.push(Line::from(vec![
                    marker.to_string().fg(if selected { MINT } else { MUTED }),
                    format!(
                        "binding {} · agent {}",
                        fit(&binding.binding_id, 8),
                        fit(&binding.agent_id, 8)
                    )
                    .fg(if selected { MINT } else { TEXT }),
                    "   ".into(),
                    format!(
                        "{} · {}{}{}",
                        mode,
                        if binding.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        if binding.configured {
                            ""
                        } else {
                            " · unconfigured"
                        },
                        if binding.verified {
                            " · verified"
                        } else {
                            " · unverified"
                        },
                    )
                    .fg(if binding.enabled { MINT } else { MUTED }),
                    if binding.awaiting_session {
                        " · awaiting session".fg(GOLD)
                    } else {
                        "".fg(MUTED)
                    },
                ]));
                lines.push(Line::from(vec![
                    "    counts  ".fg(MUTED),
                    format!(
                        "received {} · notified {} · wake {} · session {} · claimed {} · handled {}",
                        binding.received,
                        binding.notified,
                        binding.wake_requested,
                        binding.session_started,
                        binding.claimed,
                        binding.handled
                    )
                    .fg(TEXT),
                ]));
                lines.push(Line::from(vec![
                    "    bounds  ".fg(MUTED),
                    format!(
                        "coalesce {}s · {} wakes/hour · max runtime {}s",
                        binding.coalesce_seconds,
                        binding.rate_limit_per_hour,
                        binding.max_runtime_seconds
                    )
                    .fg(MUTED),
                ]));
                for failure in &binding.failures {
                    lines.push(Line::from(vec![
                        "    failure ".fg(ROSE),
                        format!(
                            "{} · {} · {}",
                            fit(&failure.failure_class, 24),
                            fit(&failure.message_id, 8),
                            fit(&failure.at, 24)
                        )
                        .fg(ROSE),
                    ]));
                }
                if selected {
                    chosen = chosen.map(|(first, _)| (first, lines.len() - 1));
                }
            }
        }
    }
    lines.push(Line::from(
        "D disables the selected binding and cancels its pending wakes · W opens from the channel list."
            .fg(MUTED),
    ));
    view_card(f, state, lines, chosen, "W · WAKE", area);
}

fn form_fact(name: &str, value: String) -> Line<'static> {
    Line::from(vec![
        format!("{name}  ").fg(MUTED),
        fit(&value, 60).fg(TEXT),
    ])
}

fn draw_coord_form(
    f: &mut Frame,
    state: &crate::tui::LiveState,
    form: &crate::tui::CoordForm,
    area: Rect,
) {
    let title = match &form.kind {
        crate::tui::CoordFormKind::Join => "JOIN · INVITATION",
        crate::tui::CoordFormKind::Grant => "GRANT · COORDINATOR",
        crate::tui::CoordFormKind::TransferConfirm { .. } => "CONFIRM · TRANSFER",
        crate::tui::CoordFormKind::ProposalConfirm { .. } => "CONFIRM · PROPOSAL",
        crate::tui::CoordFormKind::LeaveConfirm { .. } => "CONFIRM · LEAVE",
        crate::tui::CoordFormKind::JoinConfirm => "CONFIRM · JOIN",
        crate::tui::CoordFormKind::DetachConfirm => "CONFIRM · DETACH",
        crate::tui::CoordFormKind::LifecycleConfirm { action, .. } => match action.as_str() {
            "archive" => "CONFIRM · ARCHIVE",
            "restore" => "CONFIRM · RESTORE",
            "purge" => "CONFIRM · PURGE",
            _ => "CONFIRM · LIFECYCLE",
        },
        crate::tui::CoordFormKind::HistoryTrimConfirm { .. } => "CONFIRM · TRIM",
        crate::tui::CoordFormKind::HistoryPolicy { .. } => "POLICY · RETENTION",
        crate::tui::CoordFormKind::WakeDisableConfirm { .. } => "CONFIRM · DISABLE",
        crate::tui::CoordFormKind::UpdateConfirm => "CONFIRM · UPDATE",
        crate::tui::CoordFormKind::RollbackConfirm => "CONFIRM · ROLLBACK",
    };
    let mut lines = Vec::new();
    // The window covers the view, so it says itself what it is about.
    if !form.channel_name.is_empty() {
        lines.push(form_fact("Channel", format!("# {}", form.channel_name)));
    }
    if !form.profile.is_empty() {
        lines.push(form_fact("Profile", form.profile.clone()));
    }
    match &form.kind {
        crate::tui::CoordFormKind::LifecycleConfirm { phrase, .. }
        | crate::tui::CoordFormKind::HistoryTrimConfirm { phrase, .. } => {
            lines.push(Line::from(vec![
                "Phrase  ".fg(MUTED),
                phrase.clone().fg(MINT),
            ]));
        }
        crate::tui::CoordFormKind::TransferConfirm {
            target_agent_id,
            work_ids,
            duty_ids,
            include_coordinator,
        } => {
            let targets = state.transfer_targets();
            let name = targets
                .iter()
                .find(|target| target.agent_id == *target_agent_id)
                .map_or("unknown", |target| target.agent_name.as_str());
            lines.push(Line::from(vec![
                "To  ".fg(MUTED),
                tag(format!("@{}", fit(name, 32)), MINT),
                format!("  {target_agent_id}").fg(MUTED),
            ]));
            for warning in state.preview.iter().flat_map(|preview| &preview.warnings) {
                lines.push(Line::from(format!("Warning · {warning}").fg(GOLD)));
            }
            lines.push(Line::from(
                format!(
                    "{} questions · {} duties{}",
                    work_ids.len(),
                    duty_ids.len(),
                    if *include_coordinator {
                        " · the coordinator role"
                    } else {
                        ""
                    }
                )
                .fg(TEXT),
            ));
        }
        crate::tui::CoordFormKind::Grant => {
            // The field holds an ID, which tells nobody who that is.
            let id = form.fields[0].value.trim();
            let name = state
                .coord
                .iter()
                .flat_map(|coord| &coord.eligible)
                .find(|member| member.agent_id == id)
                .map_or_else(
                    || "nobody in the list".to_owned(),
                    |member| format!("@{}", fit(&member.agent_name, 32)),
                );
            lines.push(form_fact("To", name));
        }
        crate::tui::CoordFormKind::HistoryPolicy { .. } => {
            if let Some(phrase) = form.history_policy_phrase() {
                lines.push(Line::from(vec!["Phrase  ".fg(MUTED), phrase.fg(MINT)]));
            }
        }
        crate::tui::CoordFormKind::ProposalConfirm { proposal, .. } => {
            if let Some(coord) = &state.coord {
                lines.push(form_fact("To", proposal_target(coord, proposal)));
            }
            lines.push(form_fact(
                "Moves",
                format!(
                    "{} items{}",
                    proposal.item_count,
                    if proposal.include_coordinator {
                        " and the coordinator role"
                    } else {
                        ""
                    }
                ),
            ));
        }
        crate::tui::CoordFormKind::LeaveConfirm { .. } => {
            if let Some(preview) = &state.departure {
                if let Some(agent_id) = &preview.agent_id {
                    lines.push(form_fact("Leaves", state.agent_label(agent_id)));
                }
                let targets = state.transfer_targets();
                let successor = preview.successor_agent_id.as_ref().map(|id| {
                    targets
                        .iter()
                        .find(|target| &target.agent_id == id)
                        .map_or_else(|| fit(id, 40), |target| format!("@{}", target.agent_name))
                });
                lines.push(form_fact(
                    "Takes over",
                    successor.unwrap_or_else(|| "nobody".to_owned()),
                ));
                lines.push(form_fact(
                    "Left without an owner",
                    format!(
                        "{} of {} items",
                        preview.unassigned_count, preview.item_count
                    ),
                ));
                for warning in &preview.warnings {
                    lines.push(Line::from(format!("Warning · {warning}").fg(GOLD)));
                }
            }
        }
        crate::tui::CoordFormKind::DetachConfirm => {
            if let Some(detach) = &state.detach {
                lines.push(form_fact(
                    "Not sent yet",
                    format!(
                        "{} queued · {} uncertain · {} held",
                        detach.queued, detach.uncertain, detach.held
                    ),
                ));
            }
        }
        crate::tui::CoordFormKind::JoinConfirm => {
            if let Some(preview) = &state.join_preview {
                lines.push(form_fact("Origin", preview.origin.clone()));
                lines.push(form_fact("Channel", preview.channel.clone()));
                lines.push(form_fact("Channel ID", preview.channel_id.clone()));
                lines.push(form_fact("Organisation", preview.organisation.clone()));
                lines.push(form_fact("As", format!("@{}", preview.offered_agent)));
                lines.push(form_fact("Inviter", preview.inviter.clone()));
                lines.push(form_fact("History", preview.history.clone()));
                lines.push(form_fact("Expires", preview.expires_at.clone()));
            }
        }
        crate::tui::CoordFormKind::WakeDisableConfirm { binding_id } => {
            let binding = state
                .snapshot
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .channels
                        .iter()
                        .find(|channel| channel.id == form.channel_id)
                })
                .or_else(|| state.pinned_wake_channel())
                .and_then(|channel| channel.wake.as_ref())
                .and_then(|wake| {
                    let mut bindings = wake.bindings.iter();
                    bindings.find(|binding| &binding.binding_id == binding_id)
                });
            lines.push(form_fact("Binding", binding_id.clone()));
            if let Some(binding) = binding {
                let host = binding.host.as_deref().unwrap_or("no host");
                lines.push(form_fact("Agent", format!("{} · {host}", binding.agent_id)));
            }
        }
        crate::tui::CoordFormKind::UpdateConfirm => {
            let from = state.update_status.as_ref();
            let from = from.and_then(|status| status.current_release.as_deref());
            let to = state.update_check.as_ref();
            lines.push(form_fact("From", from.unwrap_or("unknown").to_owned()));
            lines.push(form_fact(
                "To",
                to.map_or("unknown", |check| &check.available_version)
                    .to_owned(),
            ));
        }
        crate::tui::CoordFormKind::RollbackConfirm => {
            if let Some(preview) = &state.update_preview {
                lines.push(form_fact("From", preview.current_version.clone()));
                lines.push(form_fact("To", preview.previous_version.clone()));
            }
        }
        _ => {}
    }
    for (index, field) in form.fields.iter().enumerate() {
        lines.push(form_field(
            field.label,
            &form.display(index),
            index == form.focus,
        ));
    }
    if !form.error.is_empty() {
        lines.push(Line::from(form.error.clone().fg(ROSE)));
    }
    lines.push(Line::from("Tab next · Enter submit · Esc cancel".fg(MUTED)));
    draw_popup(f, title, lines, 76, area);
}

fn compact_status(state: &crate::tui::LiveState) -> Line<'static> {
    if state.connected && state.overflow_reason.is_some() {
        Line::from(tag("● Partial", GOLD))
    } else if state.connected && state.paused {
        Line::from(tag("● Paused", GOLD))
    } else if state.connected {
        Line::from(tag("● Live", MINT))
    } else if state.stale_reason.is_some() {
        Line::from(tag("● STALE", GOLD))
    } else {
        Line::from(tag("● Offline", ROSE))
    }
}

fn status_line(state: &crate::tui::LiveState) -> Line<'static> {
    let profile = state.profile_bar();
    if state.connected {
        if let Some(reason) = &state.overflow_reason {
            return Line::from(vec![
                tag("● Partial", GOLD),
                format!("   {reason}").fg(GOLD),
                format!("   {profile}").fg(MUTED),
            ]);
        }
        let channels = state
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.channels.len());
        let updated = state
            .last_update
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(0);
        if state.paused {
            return Line::from(vec![
                tag("● PAUSED", GOLD),
                format!(
                    "   {channels} channels   local scheduling paused   updated {updated}s ago"
                )
                .fg(MUTED),
                format!("   {profile}").fg(MUTED),
            ]);
        }
        Line::from(vec![
            tag("● Live", MINT),
            format!("   {channels} channels   updated {updated}s ago").fg(MUTED),
            format!("   {profile}").fg(MUTED),
        ])
    } else if let Some(reason) = &state.stale_reason {
        Line::from(vec![
            tag("● STALE", GOLD),
            format!("   {reason}").fg(GOLD),
            format!("   {profile}").fg(MUTED),
        ])
    } else {
        Line::from(vec![
            tag("● Offline", ROSE),
            "   waiting for the local service".fg(MUTED),
            format!("   {profile}").fg(MUTED),
        ])
    }
}

fn offline_lines(state: &crate::tui::LiveState) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from("Waiting for the local service…".fg(TEXT)),
        Line::from("Press R to retry, Q to detach.".fg(MUTED)),
    ];
    if let Some(reason) = &state.stale_reason {
        lines.push(Line::from(reason.clone().fg(GOLD)));
    }
    if let Some(reason) = &state.overflow_reason {
        lines.push(Line::from(reason.clone().fg(GOLD)));
    }
    lines
}

fn live_sidebar(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let Some(snapshot) = &state.snapshot else {
        return;
    };
    let visible = area.height.saturating_sub(2).max(1) as usize;
    let shown: Vec<&crate::tui::ChannelView> = snapshot
        .channels
        .iter()
        .filter(|channel| !state.hidden_channels.contains_key(&channel.id))
        .collect();
    let selected = state
        .selected_channel
        .as_ref()
        .and_then(|id| shown.iter().position(|channel| &channel.id == id))
        .unwrap_or(0);
    // Group channels under a local or profile header while selection stays
    // bound to `channel_id`.
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut selected_row = 0usize;
    let mut previous: Option<Option<String>> = None;
    for channel in &shown {
        if previous.as_ref() != Some(&channel.profile) {
            let header = match &channel.profile {
                Some(name) => format!("PROFILE  {name} · {}", channel.connection),
                None => "LOCAL".to_owned(),
            };
            rows.push(Line::from(header.fg(MUTED)));
            previous = Some(channel.profile.clone());
        }
        let active = Some(&channel.id) == state.selected_channel.as_ref();
        if active {
            selected_row = rows.len();
        }
        let lifecycle = if channel.detached {
            "detached".to_owned()
        } else {
            match channel.observed.as_str() {
                "archived" | "purged" => channel.observed.clone(),
                _ => channel.desired.clone(),
            }
        };
        let mut line = Line::from(vec![
            tag(if active { "› " } else { "  " }, MINT),
            tag(fit(&channel.name, 20), if active { MINT } else { TEXT }),
            format!("  {}", fit(&lifecycle, 10)).fg(
                if matches!(lifecycle.as_str(), "archived" | "purged" | "detached") {
                    ROSE
                } else {
                    MUTED
                },
            ),
        ]);
        if active {
            line = line.bg(ACTIVE);
        }
        rows.push(line);
        rows.push(Line::from(
            format!(
                "  {} · g{} · {}/{} binds · q{} u{} h{} qn{} · {}",
                fit(&channel.desired, 8),
                channel.generation,
                channel.bindings.len(),
                channel.binding_count,
                channel.queued,
                channel.uncertain,
                channel.held,
                channel.quarantined,
                channel
                    .oldest_age
                    .map(age_text)
                    .unwrap_or_else(|| "—".to_owned()),
            )
            .fg(MUTED),
        ));
    }
    // A channel takes two rows; keep both on screen.
    let first = (selected_row + 2).saturating_sub(visible).min(selected_row);
    let window: Vec<Line<'static>> = rows.into_iter().skip(first).take(visible).collect();
    let title = if shown.is_empty() {
        "CHANNELS  0/0".to_owned()
    } else if snapshot.channel_count > shown.len() {
        format!(
            "CHANNELS  {}/{} of {}",
            selected + 1,
            shown.len(),
            snapshot.channel_count
        )
    } else {
        format!("CHANNELS  {}/{}", selected + 1, shown.len())
    };
    f.render_widget(Paragraph::new(window).block(card(title, MUTED)), area);
}

fn live_detail(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let Some(channel) = state.selected_channel() else {
        f.render_widget(
            Paragraph::new("No channels yet. Create one with channel create.")
                .block(card("CHANNEL  0/0".into(), MINT)),
            area,
        );
        return;
    };
    let summary = live_summary(channel);
    let block = card(format!("CHANNEL  {}", fit(&channel.name, 30)), MINT);
    let inside = block.inner(area);
    let frame = area.height.saturating_sub(inside.height);
    let rows = summary.line_count(inside.width) as u16;
    // Threads and messages keep three rows each, their frames included.
    let summary_height = rows
        .saturating_add(frame)
        .min(area.height.saturating_sub(6));
    let clipped = rows.saturating_add(frame) > summary_height;
    let block = if clipped {
        block.title_bottom(" more with I ".fg(GOLD))
    } else {
        block
    };
    let [summary_area, threads_area, messages_area] = Layout::vertical([
        Constraint::Length(summary_height),
        Constraint::Min(3),
        Constraint::Min(3),
    ])
    .areas(area);
    f.render_widget(summary.block(block), summary_area);
    live_threads(f, state, channel, threads_area);
    live_messages(f, state, messages_area);
}

fn live_summary(channel: &crate::tui::ChannelView) -> Paragraph<'static> {
    let mut lines = vec![
        Line::from(vec![
            tag(format!("# {}", fit(&channel.name, 32)), MINT),
            format!(
                "   {} · generation {}",
                fit(&channel.desired, 10),
                channel.generation
            )
            .fg(MUTED),
        ]),
        Line::from(vec![
            "Bindings  ".fg(MUTED),
            format!("{}/{}", channel.bindings.len(), channel.binding_count).fg(TEXT),
            "   Observed  ".fg(MUTED),
            fit(&channel.observed, 10).fg(TEXT),
            if channel.detached {
                "   Detached  ".fg(MUTED)
            } else {
                "   ".fg(MUTED)
            },
            if channel.detached {
                channel
                    .detached_at
                    .clone()
                    .unwrap_or_else(|| "yes".to_owned())
                    .fg(GOLD)
            } else {
                "".fg(MUTED)
            },
        ]),
    ];
    lines.push(Line::from(vec![
        "Queue  ".fg(MUTED),
        format!(
            "{} queued · {} uncertain · {} held",
            channel.queued, channel.uncertain, channel.held
        )
        .fg(if channel.queued + channel.uncertain + channel.held > 0 {
            GOLD
        } else {
            TEXT
        }),
        "   Oldest  ".fg(MUTED),
        channel
            .oldest_age
            .map(age_text)
            .unwrap_or_else(|| "—".to_owned())
            .fg(TEXT),
    ]));
    if let Some(profile) = &channel.profile {
        lines.push(Line::from(vec![
            "Profile  ".fg(MUTED),
            format!("{profile} · {}", channel.connection).fg(TEXT),
            "   Visible from  ".fg(MUTED),
            channel.visible_from_seq.to_string().fg(TEXT),
        ]));
        let state_color = match channel.sync_state.as_str() {
            "idle" => MINT,
            "catching_up" | "snapshot" => GOLD,
            _ => ROSE,
        };
        let lag = channel
            .lag
            .map(|lag| lag.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        lines.push(Line::from(vec![
            "Sync  ".fg(MUTED),
            format!("{} · lag {lag}", channel.sync_state).fg(state_color),
            "   Cursor  ".fg(MUTED),
            channel.last_seq.to_string().fg(TEXT),
        ]));
    }
    // Before the lists, so a short window still says that something is missing.
    let truncation = match (channel.truncated, channel.bindings_truncated) {
        (true, true) => Some("Bindings and history truncated"),
        (true, false) => Some("History truncated · recent messages only"),
        (false, true) => Some("Bindings truncated · more bindings on disk"),
        (false, false) => None,
    };
    if let Some(text) = truncation {
        lines.push(Line::from(text.fg(GOLD)));
    }
    if channel.bindings.is_empty() {
        lines.push(Line::from("No workspace bindings.".fg(MUTED)));
    } else {
        for binding in channel.bindings.iter().take(1) {
            let disabled = if binding.enabled { "" } else { "  disabled" };
            let root = if binding.root_truncated {
                format!("{}…", fit(&binding.root, 44))
            } else {
                fit(&binding.root, 48)
            };
            lines.push(Line::from(vec![
                tag(format!("@{}", fit(&binding.agent, 18)), SKY),
                format!("  {root}").fg(MUTED),
                disabled.fg(ROSE),
            ]));
        }
        let extra = channel
            .binding_count
            .saturating_sub(channel.bindings.len().min(1));
        if extra > 0 {
            lines.push(Line::from(format!("  +{extra} more bindings").fg(MUTED)));
        }
    }
    for draft in channel.held_drafts.iter().take(2) {
        lines.push(Line::from(vec![
            "Held  ".fg(GOLD),
            format!(
                "{} · {} · op {} · msg {}",
                fit(&draft.reason, 32),
                draft.age.map(age_text).unwrap_or_else(|| "—".to_owned()),
                draft.operation_id,
                draft.message_id
            )
            .fg(GOLD),
        ]));
    }
    if channel.held > channel.held_drafts.len().min(2) {
        lines.push(Line::from(
            format!(
                "  +{} more held drafts · queue list shows every ID",
                channel.held - channel.held_drafts.len().min(2)
            )
            .fg(MUTED),
        ));
    }
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

fn live_threads(
    f: &mut Frame,
    state: &crate::tui::LiveState,
    channel: &crate::tui::ChannelView,
    area: Rect,
) {
    let visible = area.height.saturating_sub(2).max(1) as usize;
    let selected = state
        .selected_thread
        .as_ref()
        .and_then(|id| channel.threads.iter().position(|thread| &thread.id == id))
        .unwrap_or(0);
    let first = selected.saturating_sub(visible.saturating_sub(1));
    let mut rows = Vec::new();
    if channel.threads.is_empty() {
        rows.push(Line::from("No threads yet.".fg(MUTED)));
    } else {
        for thread in channel.threads.iter().skip(first).take(visible) {
            let active = Some(&thread.id) == state.selected_thread.as_ref();
            let mut line = Line::from(vec![
                tag(if active { "› " } else { "  " }, MINT),
                tag(fit(&thread.subject, 36), if active { MINT } else { TEXT }),
                format!(
                    "   {}/{} msgs  @{}",
                    thread.messages.len(),
                    thread.message_count,
                    thread.participants.join(" @")
                )
                .fg(MUTED),
            ]);
            if active {
                line = line.bg(ACTIVE);
            }
            rows.push(line);
        }
    }
    let title = if channel.threads.is_empty() {
        if channel.thread_count > 0 {
            format!("THREADS  0/{}", channel.thread_count)
        } else {
            "THREADS  0/0".to_owned()
        }
    } else if channel.thread_count > channel.threads.len() {
        format!(
            "THREADS  {}/{}",
            channel.threads.len(),
            channel.thread_count
        )
    } else {
        format!(
            "THREADS  {}/{}",
            channel.threads.len(),
            channel.threads.len()
        )
    };
    f.render_widget(Paragraph::new(rows).block(card(title, MUTED)), area);
}

fn live_messages(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let mut lines = Vec::new();
    let title = if let Some(thread) = state.selected_thread() {
        if thread.message_count > thread.messages.len() {
            lines.push(Line::from(
                format!(
                    "Showing recent {} of {} messages.",
                    thread.messages.len(),
                    thread.message_count
                )
                .fg(GOLD),
            ));
        }
        for message in &thread.messages {
            let recipient = message.recipient.as_deref().unwrap_or("channel");
            let sender = message
                .attribution
                .as_ref()
                .map(|attribution| attribution.label())
                .unwrap_or_else(|| message.sender.clone());
            let mut header = vec![
                tag(format!("@{}", fit(&sender, 80)), SKY),
                " → ".fg(MUTED),
                tag(format!("@{}", fit(recipient, 16)), SKY),
                format!("   {}", fit(&message.kind, 12)).fg(GOLD),
                format!("   {}", fit(&message.created_at, 24)).fg(MUTED),
            ];
            if message.requires_response {
                header.push("   response needed".fg(GOLD));
            }
            lines.push(Line::from(header));
            if !message.subject.is_empty() {
                lines.push(Line::from(
                    format!("  {}", fit(&message.subject, 72)).fg(TEXT),
                ));
            }
            if !message.body.is_empty() {
                for line in message.body.lines() {
                    lines.push(Line::from(format!("  {line}").fg(TEXT)));
                }
            }
            for attachment in &message.attachments {
                let mut label = format!(
                    "  [file {}] {} ({}, {})",
                    attachment.file_id,
                    fit(&attachment.name, 48),
                    size_label(attachment.size_bytes),
                    fit(&attachment.state, 16)
                );
                if let Some(error) = &attachment.error {
                    label.push_str(&format!(" · {}", fit(error, 24)));
                }
                let color = if attachment.state == "verified" {
                    MUTED
                } else {
                    GOLD
                };
                lines.push(Line::from(label).fg(color));
            }
            if message.body_truncated {
                lines.push(Line::from("  [body truncated]".fg(GOLD)));
            }
            lines.push(Line::default());
        }
        format!(
            "MESSAGES  {}/{}  {}  · {}",
            thread.messages.len(),
            thread.message_count,
            fit(&thread.subject, 30),
            thread_state_label(thread)
        )
    } else {
        lines.push(Line::from("Select a thread with ← →.".fg(MUTED)));
        "MESSAGES  0/0".to_owned()
    };
    let block = card(title, MUTED);
    let inner_width = block.inner(area).width.max(1);
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    // `ratatui-widgets 0.3.2` `Paragraph::line_count(width)` passes `width`
    // directly to `WordWrapper` (only adding `Block::vertical_space()`), so
    // `inner_width` is the exact wrapping width used during render.
    let rows = paragraph.line_count(inner_width);
    let max_scroll = rows.saturating_sub(area.height as usize);
    state.message_rows.set(max_scroll);
    let scroll = state.message_scroll.min(max_scroll).min(u16::MAX as usize) as u16;
    f.render_widget(paragraph.scroll((scroll, 0)), area);
}

/// The thread header's derived state and requester. A resolved thread never
/// renders as open; the state comes from the messages, not a stored column.
fn thread_state_label(thread: &crate::tui::ThreadView) -> String {
    match thread.requester.as_deref() {
        Some(requester) => format!(
            "{} · requester @{}",
            fit(&thread.state, 24),
            fit(requester, 16)
        ),
        None => fit(&thread.state, 32),
    }
}

fn fit(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A bounded attachment size label; never renders the digest.
fn size_label(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{} MiB", bytes / (1024 * 1024))
    }
}

/// A short age label for queued, uncertain and held items.
fn age_text(seconds: i64) -> String {
    match seconds.max(0) {
        0..=59 => format!("{}s", seconds.max(0)),
        60..=3599 => format!("{}m", seconds.max(0) / 60),
        3600..=86399 => format!("{}h", seconds.max(0) / 3600),
        _ => format!("{}d", seconds.max(0) / 86400),
    }
}

fn sidebar_view(f: &mut Frame, app: &App, area: Rect) {
    let mut rows = vec![];
    let height = if area.height >= 14 { 3 } else { 2 };
    let count = (area.height as usize - 2) / height;
    let first = (app.index + 1).saturating_sub(count);
    for (i, c) in app.channels.iter().enumerate().skip(first).take(count) {
        let selected = i == app.index;
        let mut label = Line::from(vec![
            tag(if selected { "› " } else { "  " }, MINT),
            tag(c.name.clone(), if selected { MINT } else { TEXT }),
        ]);
        if selected {
            label = label.bg(ACTIVE);
        }
        rows.push(label);
        let s = app.status(c);
        let tone = match s {
            "running" => MINT,
            "archived" | "eligible" => ROSE,
            _ => GOLD,
        };
        rows.push(Line::from(vec![
            format!("  {s} ").fg(tone),
            format!("@{}", c.agent).fg(MUTED),
        ]));
        if height == 3 {
            rows.push(Line::default());
        }
    }
    let title = if app.channels.is_empty() {
        "CHANNELS".into()
    } else {
        format!("CHANNELS  {}/{}", app.index + 1, app.channels.len())
    };
    f.render_widget(Paragraph::new(rows).block(card(title, MUTED)), area);
}

fn detail(f: &mut Frame, app: &App, area: Rect) {
    let Some(c) = app.selected() else {
        f.render_widget(
            Paragraph::new("N creates a channel. J joins one.").block(card("WELCOME".into(), MINT)),
            area,
        );
        return;
    };
    let mut lines = vec![Line::from(vec![
        tag(c.identity(Some(&c.agent)), SKY),
        format!(
            "  ·  {}   {}",
            if c.admin { "admin view" } else { "member view" },
            c.id
        )
        .fg(MUTED),
    ])];
    if c.phase != Phase::Open {
        lines.push(Line::from(tag(
            format!("Remote channel {}", app.status(c)),
            ROSE,
        )));
        lines.push("Writes frozen. R restores to stopped.".into());
        lines.push(
            if c.phase == Phase::Archived {
                "G simulates seven days passing."
            } else {
                "D previews permanent removal."
            }
            .into(),
        );
    } else {
        lines.push(Line::from(vec![
            "Coordinator  ".fg(MUTED),
            tag(c.identity(c.role.current()), MINT),
            format!("   v{}", c.role.revision()).fg(MUTED),
        ]));
        if area.height >= 18 && area.width >= 60 && c.peers.len() <= 3 {
            for name in &c.peers {
                lines.push(Line::from(vec![
                    "Peer   ".fg(MUTED),
                    c.identity(Some(name)).fg(TEXT),
                ]));
            }
        } else {
            lines.push(Line::from(
                format!("I  People · {} agents", 1 + c.peers.len()).fg(MUTED),
            ));
        }
        if c.pending {
            lines.push(Line::from(tag("1 message queued locally", GOLD)));
        }
        if let Some(m) = c.messages.get(c.thread) {
            let roomy = area.height >= 21;
            if roomy {
                lines.push(Line::default());
            }
            lines.push(Line::from(tag(
                format!("INBOX    {}/{}", c.thread + 1, c.messages.len()),
                MUTED,
            )));
            for (i, msg) in c.messages.iter().enumerate() {
                if i == c.thread {
                    lines.push(Line::from(tag(format!("› {}", msg.subject), MINT)).bg(ACTIVE));
                } else if roomy {
                    lines.push(Line::from(format!("  {}", msg.subject).fg(MUTED)));
                }
            }
            if roomy {
                lines.push(Line::default());
            }
            lines.push(Line::from(vec![
                tag(format!("@{} · {}   ", m.from, m.origin), SKY),
                tag(m.kind, GOLD),
            ]));
            let mut work = vec![
                "Work    ".fg(MUTED),
                tag(c.identity(m.work.holder.as_deref()), SKY),
            ];
            if let Some(old) = &m.work.previous {
                work.push(format!("   from @{old}").fg(GOLD));
            }
            lines.push(Line::from(work));
            lines.push(m.body.into());
            if !m.file.is_empty() {
                if roomy {
                    lines.push(Line::default());
                }
                lines.push(Line::from(vec!["File   ".fg(MUTED), m.file.fg(SKY)]));
            }
        } else {
            lines.push(Line::default());
            lines.push("No messages yet.".into());
        }
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(card(
                format!(
                    "# {}  ·  {}",
                    c.name,
                    if c.open_join { "open" } else { "private" }
                ),
                MINT,
            ))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn popup(f: &mut Frame, app: &App, d: &Dialog) {
    let area = f.area();
    let w = area.width.min(72) - 2;
    let h = 16;
    let rect = Rect::new((area.width - w) / 2, (area.height - h) / 2, w, h);
    let picked = || app.selected().expect("channel action requires selection");
    let (title, desc, prompt) = match d.action {
        Action::Create => (
            "New channel",
            "Use a lowercase name up to 32 characters. Private by default. Append +open to allow team members to join."
                .into(),
            d.name
                .as_ref()
                .map_or("Channel name or project +open".into(), |n| format!("Your agent in #{n}")),
        ),
        Action::Join => {
            let samples = app
                .available
                .iter()
                .rev()
                .filter(|c| !c.agent.is_empty())
                .take(2)
                .map(|c| format!("{}   #{} as @{}", c.id, c.name, c.agent))
                .collect::<Vec<_>>()
                .join("\n");
            (
                "Join channel",
                format!(
                    "For an open channel enter project/your-name\nOr use a sample membership code\n{samples}"
                ),
                "channel/agent or invitation code".into(),
            )
        }
        Action::Agent => (
            "Add agent",
            format!(
                "Add a simulated member to #{}. No invitation will be sent.",
                picked().name
            ),
            "Agent name".into(),
        ),
        Action::Leave => {
            let c = picked();
            let count = c
                .messages
                .iter()
                .filter(|m| m.work.holder.as_ref() == Some(&c.agent))
                .count();
            let is_coord = c.role.current() == Some(c.agent.as_str());
            (
                "Leave as this agent",
                format!(
                    "{} will leave #{}. Other agents stay.\n{count} work items · coordinator {}\nChoose a successor for both or leave them unassigned.",
                    c.identity(Some(&c.agent)),
                    c.name,
                    if is_coord { "yes" } else { "no" }
                ),
                "Type LEAVE or LEAVE agent-name".into(),
            )
        }
        Action::Coordinate(_) => {
            let c = picked();
            let old = c.identity(c.role.current());
            if let Some(t) = &d.name {
                let next = c.identity((t != "-").then_some(t.as_str()));
                let note: String = if c.role.current().is_some() {
                    "Ask the former coordinator to stand down.".into()
                } else {
                    "First assignment. No stand-down needed.".into()
                };
                (
                    "Confirm coordinator",
                    format!(
                        "#{}    {old} → {next}\nNotify all {} members. {note}\nCurrent work assignments stay unchanged.",
                        c.name,
                        c.roster().len()
                    ),
                    "Press Enter to confirm".into(),
                )
            } else {
                (
                    "Channel coordinator",
                    format!(
                        "#{}   Current {old}\nChoose a member or use - to clear the role.\n{}",
                        c.name,
                        c.roster()
                            .into_iter()
                            .take(6)
                            .collect::<Vec<_>>()
                            .join("   ")
                    ),
                    "Agent name or -".into(),
                )
            }
        }
        Action::Transfer { thread, .. } => {
            let c = picked();
            let m = &c.messages[thread];
            let old = c.identity(m.work.holder.as_deref());
            if let Some(t) = &d.name {
                let target = c.identity(Some(t.trim_end_matches(" +role")));
                let scope = if t.ends_with(" +role") {
                    "Work and coordinator role. Notify the whole channel."
                } else {
                    "Work only. The coordinator stays unchanged."
                };
                (
                    "Confirm handover",
                    format!(
                        "{}\n{old} → {target}\n{scope}\nCheck running work before resuming.",
                        m.subject
                    ),
                    "Press Enter to confirm".into(),
                )
            } else {
                (
                    "Transfer this work",
                    format!(
                        "{}\nAssigned to {old} · Coordinator {}\nUse +role only if the assignee is the coordinator.\nThis simulates an approved transfer.",
                        m.subject,
                        label(c.role.current())
                    ),
                    "agent-name or agent-name +role".into(),
                )
            }
        }
        Action::Roster(page) => {
            let c = picked();
            let roster = c.roster();
            let pages = roster.len().div_ceil(ROSTER_PAGE);
            let rows = roster.iter()
                .skip(page * ROSTER_PAGE)
                .take(ROSTER_PAGE)
                .map(|name| {
                    let marker = if name == &c.agent { "› " } else { "  " };
                    format!("{marker}{}", c.identity(Some(name)))
                })
                .collect::<Vec<_>>().join("\n");
            (
                "People · sample identities",
                format!("#{}   Page {} of {pages}\n\n{rows}", c.name, page + 1),
                "← →  Page     Enter or Esc  Close".into(),
            )
        }
        Action::Handover => {
            let c = picked();
            let desc = if let Some(e) = c.role.latest() {
                let stand = e
                    .from
                    .as_ref()
                    .map_or("No outgoing coordinator.".to_owned(), |a| {
                        format!(
                            "@{a} stand down · {}",
                            if e.acknowledged {
                                "acknowledged"
                            } else {
                                "pending"
                            }
                        )
                    });
                format!(
                    "#{}   Change {}   {} → {}\nChannel notice for {} members.\n{stand}\nWork items affected by this change    {}",
                    c.name,
                    c.role.revision(),
                    c.identity(e.from.as_deref()),
                    c.identity(e.to.as_deref()),
                    e.audience.len(), e.work_count
                )
            } else {
                "No coordinator changes yet.".into()
            };
            let can_ack = c.admin
                && !app.paused
                && !app.offline
                && c.enabled
                && c.role
                    .latest()
                    .is_some_and(|e| e.from.is_some() && !e.acknowledged);
            (
                "Latest coordinator notice",
                desc,
                if can_ack {
                    "ACK simulates the outgoing reply. Enter closes."
                } else {
                    "Press Enter to close."
                }
                .into(),
            )
        }
        Action::Detach => (
            "Detach locally",
            format!(
                "Remove #{} from this device only. J lets you rejoin.",
                picked().name
            ),
            "Type DETACH".into(),
        ),
        Action::Archive | Action::Purge => {
            let c = picked();
            let (title, impact) = if d.action == Action::Archive {
                (
                    "Archive remote channel",
                    "Freeze writes on all devices. Restore during the next seven days.",
                )
            } else {
                (
                    "Purge remote channel",
                    "Permanently remove remote history and files. Local copies may remain.",
                )
            };
            (
                title,
                format!(
                    "{impact}\n\n{} agents   ·   {} threads   ·   simulated",
                    c.peers.len() + 1,
                    c.messages.len()
                ),
                format!("Type {}", c.phrase()),
            )
        }
    };
    let tone = if matches!(d.action, Action::Archive | Action::Purge) {
        ROSE
    } else {
        MINT
    };
    let mut lines = vec![Line::default()];
    lines.extend(desc.lines().map(|line| Line::from(line.fg(TEXT))));
    lines.extend([Line::default(), Line::from(tag(prompt, tone))]);
    if !matches!(d.action, Action::Roster(_)) {
        lines.extend([
            Line::from(vec![format!("> {}", d.input).fg(TEXT), tag("▏", MINT)]).bg(BAR),
            Line::from(d.error.as_str().fg(ROSE)),
            Line::default(),
            Line::from("Enter  Continue       Esc  Cancel".fg(MUTED)),
        ]);
    }
    for cell in &mut f.buffer_mut().content {
        cell.fg = Color::Rgb(80, 99, 124);
        cell.bg = BG;
    }
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines)
            .block(card(title.into(), tone).border_style(Style::new().fg(tone)))
            .wrap(Wrap { trim: false }),
        rect,
    );
}
