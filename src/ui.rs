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
        for cell in &mut f.buffer_mut().content {
            cell.fg = Color::Reset;
            cell.bg = Color::Reset;
        }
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
