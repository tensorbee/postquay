use crate::coordinator::label;
use crate::model::{Action, App, Dialog, Phase, ROSTER_PAGE};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};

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

pub fn draw(f: &mut Frame, app: &App, color: bool) {
    let area = f.area();
    f.render_widget(Block::new().bg(BG).fg(TEXT), area);
    if area.width < 64 || area.height < 20 {
        f.render_widget(
            Paragraph::new("Postquay  /  Resize to 64 × 20 or larger").wrap(Wrap { trim: true }),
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
            tag("  ◈  POSTQUAY    ", MINT),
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
    if !color {
        reset_cells(f);
    }
}

fn reset_cells(f: &mut Frame) {
    for cell in &mut f.buffer_mut().content {
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
    }
}

/// Draw the daemon-backed live operator view.
pub fn draw_live(f: &mut Frame, state: &crate::tui::LiveState, color: bool) {
    let area = f.area();
    f.render_widget(Block::new().bg(BG).fg(TEXT), area);
    if area.width < crate::tui::MIN_WIDTH || area.height < crate::tui::MIN_HEIGHT {
        let lines = vec![
            Line::from(tag("POSTQUAY", MINT)),
            compact_status(state),
            Line::from(
                format!(
                    "  Resize to {}×{}+",
                    crate::tui::MIN_WIDTH,
                    crate::tui::MIN_HEIGHT
                )
                .fg(MUTED),
            ),
            Line::from("  Q Detach".fg(MUTED)),
        ];
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
        if !color {
            reset_cells(f);
        }
        return;
    }

    let [header, status, body, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(10),
        Constraint::Length(3),
    ])
    .areas(area);
    let head = vec![
        tag("  ◈  POSTQUAY LIVE    ", MINT),
        tag("LOCAL DAEMON", SKY),
        "    live operator view".fg(MUTED),
    ];
    f.render_widget(Paragraph::new(Line::from(head)).bg(BAR), header);
    f.render_widget(Paragraph::new(status_line(state)), status);

    let body = body.inner(Margin::new(1, 0));
    if state.snapshot.is_none() {
        f.render_widget(
            Paragraph::new(offline_lines(state))
                .block(card("WAITING".into(), GOLD))
                .wrap(Wrap { trim: false }),
            body,
        );
    } else {
        let sidebar = body.width.clamp(20, 34);
        let [left, right] = Layout::horizontal([Constraint::Length(sidebar), Constraint::Fill(1)])
            .spacing(1)
            .areas(body);
        live_sidebar(f, state, left);
        live_detail(f, state, right);
    }

    let (navigation, actions) = if area.width >= 100 {
        (
            "  ↑↓ Channel   ←→ Thread   PgUp/PgDn Messages   Home/End   I Roster   R Refresh   Q Detach",
            "  N New channel   B Bind workspace   S Start channel   X Stop channel   P Pause   U Resume",
        )
    } else {
        (
            "  ↑↓ Ch   ←→ Th   PgUp/PgDn Msgs   Home/End   I Roster   R Refresh   Q Detach",
            "  N New   B Bind   S Start   X Stop   P Pause   U Resume",
        )
    };
    let mut controls = vec![
        Line::from(navigation.fg(MUTED)),
        Line::from(actions.fg(MUTED)),
    ];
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
    controls.push(notice);
    f.render_widget(Paragraph::new(controls).bg(BAR), keys);
    if state.show_roster {
        draw_roster(f, state, area);
    }
    if let Some(form) = &state.form {
        draw_form(f, form, area);
    }
    if !color {
        reset_cells(f);
    }
}

fn draw_roster(f: &mut Frame, state: &crate::tui::LiveState, area: Rect) {
    let width = area.width.clamp(1, 92);
    let rows = state
        .selected_channel()
        .map_or(0, |channel| channel.roster.len());
    let desired_height = (rows as u16).saturating_add(3);
    let height = desired_height.min(area.height).max(4);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, popup);
    let mut lines = Vec::new();
    match state.selected_channel() {
        None => lines.push(Line::from("Select a channel first.".fg(MUTED))),
        Some(channel) if channel.roster.is_empty() => {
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
        }
    }
    lines.push(Line::from(
        "I close · labels bounded · full IDs in JSON".fg(MUTED),
    ));
    f.render_widget(
        Paragraph::new(lines)
            .block(card("ROSTER · SESSIONS".into(), MINT))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_form(f: &mut Frame, form: &crate::tui::FormState, area: Rect) {
    let bind = form.kind == crate::tui::FormKind::Bind;
    let width = area.width.clamp(1, 76);
    let desired_height = (if bind { 9 } else { 8 }) + usize::from(!form.error.is_empty());
    let height = (desired_height as u16).min(area.height).max(1);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, popup);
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
    f.render_widget(
        Paragraph::new(lines)
            .block(card(title.into(), MINT))
            .wrap(Wrap { trim: false }),
        popup,
    );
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
    let visible = (area.height.saturating_sub(2) / 2).max(1) as usize;
    let selected = state
        .selected_channel
        .as_ref()
        .and_then(|id| {
            snapshot
                .channels
                .iter()
                .position(|channel| &channel.id == id)
        })
        .unwrap_or(0);
    // Group channels under a local or profile header while selection stays
    // bound to `channel_id`.
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut selected_row = 0usize;
    let mut previous: Option<Option<String>> = None;
    for channel in &snapshot.channels {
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
        let mut line = Line::from(vec![
            tag(if active { "› " } else { "  " }, MINT),
            tag(fit(&channel.name, 20), if active { MINT } else { TEXT }),
        ]);
        if active {
            line = line.bg(ACTIVE);
        }
        rows.push(line);
        rows.push(Line::from(
            format!(
                "  {} · g{} · {}/{} binds · q{} u{} h{} · {}",
                fit(&channel.desired, 8),
                channel.generation,
                channel.bindings.len(),
                channel.binding_count,
                channel.queued,
                channel.uncertain,
                channel.held,
                channel
                    .oldest_age
                    .map(age_text)
                    .unwrap_or_else(|| "—".to_owned()),
            )
            .fg(MUTED),
        ));
    }
    let first = selected_row.saturating_sub(visible.saturating_sub(1));
    let window: Vec<Line<'static>> = rows.into_iter().skip(first).take(visible).collect();
    let title = if snapshot.channels.is_empty() {
        "CHANNELS  0/0".to_owned()
    } else if snapshot.channel_count > snapshot.channels.len() {
        format!(
            "CHANNELS  {}/{} of {}",
            selected + 1,
            snapshot.channels.len(),
            snapshot.channel_count
        )
    } else {
        format!("CHANNELS  {}/{}", selected + 1, snapshot.channels.len())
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
    let summary_height = if channel.held_drafts.is_empty() {
        7
    } else {
        7 + channel.held_drafts.len().min(2) as u16
    };
    let [summary, threads_area, messages_area] = Layout::vertical([
        Constraint::Length(summary_height),
        Constraint::Min(3),
        Constraint::Min(3),
    ])
    .areas(area);
    live_summary(f, channel, summary);
    live_threads(f, state, channel, threads_area);
    live_messages(f, state, messages_area);
}

fn live_summary(f: &mut Frame, channel: &crate::tui::ChannelView, area: Rect) {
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
    let truncation = match (channel.truncated, channel.bindings_truncated) {
        (true, true) => Some("Bindings and history truncated"),
        (true, false) => Some("History truncated · recent messages only"),
        (false, true) => Some("Bindings truncated · more bindings on disk"),
        (false, false) => None,
    };
    if let Some(text) = truncation {
        lines.push(Line::from(text.fg(GOLD)));
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(card(format!("CHANNEL  {}", fit(&channel.name, 30)), MINT))
            .wrap(Wrap { trim: false }),
        area,
    );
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
                lines.push(Line::from(format!("  {}", message.body).fg(TEXT)));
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
