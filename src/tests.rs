use crate::{
    model::{App, Phase},
    ui,
};
use crossterm::event::KeyCode::*;
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

fn type_keys(a: &mut App, s: &str) {
    for ch in s.chars() {
        assert!(a.handle(match ch {
            '\n' => Enter,
            '\x1b' => Esc,
            _ => Char(ch),
        }));
    }
}

fn render(a: &App, w: u16, h: u16, color: bool) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| ui::draw(f, a, ui::RenderOptions::colored(color)))
        .unwrap();
    term.backend().buffer().clone()
}

fn text(buf: &Buffer) -> String {
    buf.content
        .chunks(buf.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn independent_state_and_thread_focus() {
    let mut a = App::default();
    a.handle(Right);
    type_keys(&mut a, "s");
    a.handle(Down);
    assert_eq!(a.selected().unwrap().thread, 0);
    assert_eq!(a.status(a.selected().unwrap()), "running");
    type_keys(&mut a, "p");
    assert_eq!(a.status(a.selected().unwrap()), "paused");
    type_keys(&mut a, "p");
    a.handle(Up);
    assert_eq!(a.selected().unwrap().thread, 1);
    assert_eq!(a.status(a.selected().unwrap()), "stopped");
}

#[test]
fn add_channel_and_peers() {
    let mut a = App::default();
    type_keys(&mut a, "n../invalid\n");
    assert!(!a.dialog.as_ref().unwrap().error.is_empty());
    type_keys(&mut a, "\x1bncleanroom\n");
    assert!(a.dialog.as_ref().unwrap().error.contains("taken"));
    type_keys(&mut a, "\x1bnquay\nops\naops\n");
    assert!(a.selected().unwrap().peers.is_empty());
    type_keys(&mut a, "\x1baowner\n");
    assert_eq!(a.selected().unwrap().name, "quay");
    assert_eq!(a.selected().unwrap().peers, ["owner"]);
    assert_eq!(a.channels.len(), 5);
}

#[test]
fn membership_and_pending_guards() {
    let mut a = App::default();
    a.handle(Down);
    a.handle(Down);
    type_keys(&mut a, "l");
    assert!(a.dialog.is_none());
    assert!(a.notice.contains("queued"));
    type_keys(&mut a, "j7dc2a502\nd");
    assert!(a.dialog.is_none());
    assert!(a.notice.contains("administrator"));
    type_keys(&mut a, "lDETACH\n");
    assert_eq!(a.channels.len(), 4);
    type_keys(&mut a, "j7dc2a502\n");
    assert_eq!(a.selected().unwrap().name, "field-notes");
}

#[test]
fn archive_restore_and_purge() {
    let mut a = App::default();
    type_keys(&mut a, "odnjaro");
    assert!(a.dialog.is_none());
    type_keys(&mut a, "dARCHIVE payroll 53ba072c\n\x1b");
    assert_eq!(a.channels[0].phase, Phase::Open);
    type_keys(&mut a, "dARCHIVE cleanroom 53ba072c\nd");
    assert!(a.dialog.is_none());
    assert_eq!(a.channels[0].phase, Phase::Archived);
    type_keys(&mut a, "r");
    assert_eq!(a.status(&a.channels[0]), "stopped");
    type_keys(
        &mut a,
        "dARCHIVE cleanroom 53ba072c\ngdPURGE cleanroom 53ba072c\n",
    );
    assert_eq!(a.channels.len(), 3);
    assert_eq!(a.selected().unwrap().name, "payroll");
}

#[test]
fn empty_list_recovery() {
    let mut a = App::default();
    a.channels.truncate(1);
    type_keys(&mut a, "lDETACH\nd");
    assert!(a.selected().is_none());
    assert!(text(&render(&a, 80, 24, false)).contains("WELCOME"));
    type_keys(&mut a, "j53ba072c\n");
    assert_eq!(a.selected().unwrap().name, "cleanroom");
}

#[test]
fn layout_and_confirmation_are_visible() {
    let mut a = App::default();
    for (w, h) in [(64, 20), (80, 24), (104, 32)] {
        let screen = text(&render(&a, w, h, false));
        assert!(
            screen.contains("SANDBOX") && screen.contains("cleanroom") && screen.contains("Q Quit")
        );
        type_keys(&mut a, "d");
        let confirm = text(&render(&a, w, h, true));
        assert!(!confirm.contains("days.3"));
        assert!(confirm.contains("ARCHIVE cleanroom 53ba072c") && confirm.contains("Esc  Cancel"));
        type_keys(&mut a, "\x1b");
    }
    assert!(text(&render(&a, 30, 6, false)).contains("Resize"));
}

#[test]
fn optional_coordinator_is_scoped_and_announced() {
    let mut a = App::default();
    assert!(a.channels.iter().all(|c| c.role.current().is_none()));
    type_keys(&mut a, "cinfra\n\x1b");
    assert_eq!(a.channels[0].role.revision(), 0);
    type_keys(&mut a, "cinfra\n\ncowner\n\nh");
    let change = a.channels[0].role.latest().unwrap();
    assert_eq!(change.audience, ["infra", "owner", "validator"]);
    assert!(!change.acknowledged);
    let view = text(&render(&a, 80, 24, false));
    assert!(view.contains("@infra stand down") && view.contains("pending"));
    type_keys(&mut a, "ACK\n");
    assert!(a.channels[0].role.latest().unwrap().acknowledged);
    assert_eq!(a.channels[0].role.current(), Some("owner"));
    assert!(a.channels[1].role.current().is_none());
    type_keys(&mut a, "c-\n\n");
    assert!(a.channels[0].role.current().is_none());
    assert_eq!(a.channels[0].messages[0].work.revision, 0);
}

#[test]
fn delayed_receipt_and_stale_change_cannot_replace_new_holder() {
    let mut a = App::default();
    type_keys(&mut a, "cinfra\n\ncowner\n\ncinfra\n\n");
    let c = &mut a.channels[0];
    assert!(c.role.acknowledge(2, "owner").is_err());
    c.role.acknowledge(2, "infra").unwrap();
    assert_eq!(c.role.current(), Some("infra"));
    assert!(!c.role.latest().unwrap().acknowledged);
    assert!(c.role.change(2, None, c.roster(), 0).is_err());
    assert_eq!(c.role.revision(), 3);
}

#[test]
fn takeover_is_scoped_and_combined_transfer_is_atomic() {
    let mut a = App::default();
    type_keys(&mut a, "cinfra\n\ntowner +role\n\n");
    let c = &mut a.channels[0];
    assert_eq!(c.role.current(), Some("owner"));
    assert_eq!(c.role.latest().unwrap().work_count, 1);
    assert_eq!(c.messages[0].work.previous.as_deref(), Some("infra"));
    assert_eq!(c.messages[0].work.holder.as_deref(), Some("owner"));
    assert_eq!(c.messages[0].from, "owner");
    assert_eq!(c.messages[2].work.holder.as_deref(), Some("infra"));
    assert!(c.transfer(0, 1, "validator", Some(1)).is_err());
    assert!(c.transfer(0, 0, "validator", Some(2)).is_err());
    assert!(c.transfer(0, 1, "unknown", Some(2)).is_err());
    assert_eq!(c.messages[0].work.revision, 1);
    assert_eq!(c.role.revision(), 2);
    type_keys(&mut a, "tinfra\n\n");
    assert_eq!(a.channels[0].role.current(), Some("owner"));
    assert_eq!(
        a.channels[0].messages[0].work.holder.as_deref(),
        Some("infra")
    );
}

#[test]
fn open_join_and_voluntary_departure_with_successor() {
    let mut a = App::default();
    type_keys(&mut a, "jcleanroom/pilot\nbcinfra\n\nvLEAVE pilot\n");
    let c = a.selected().unwrap();
    assert_eq!(c.agent, "pilot");
    assert_eq!(c.role.current(), Some("pilot"));
    assert!(c.role.latest().unwrap().acknowledged);
    assert_eq!(c.messages[0].work.holder.as_deref(), Some("pilot"));
    assert_eq!(c.messages[1].work.holder.as_deref(), Some("validator"));
    assert!(!c.roster().contains(&"infra".to_string()));
    type_keys(&mut a, "jcleanroom/infra\n");
    assert!(a.dialog.as_ref().unwrap().error.contains("retired"));
}

#[test]
fn leave_releases_work_and_does_not_delete_history() {
    let mut a = App::default();
    type_keys(&mut a, "cinfra\n\nvLEAVE ghost\n");
    assert!(a.dialog.is_some());
    assert_eq!(a.channels[0].role.current(), Some("infra"));
    type_keys(&mut a, "\x1bvLEAVE\nj53ba072c\n");
    assert!(a.dialog.is_some());
    type_keys(&mut a, "\x1bjcleanroom/junior\n");
    let c = a.selected().unwrap();
    assert!(c.role.current().is_none());
    assert!(c.messages[0].work.holder.is_none());
    assert_eq!(c.messages.len(), 3);
}

#[test]
fn membership_policy_and_offline_guards() {
    let mut a = App::default();
    type_keys(&mut a, "jpayroll/guest\n");
    assert!(a.dialog.is_some());
    type_keys(&mut a, "\x1bnteam +open\nlead\njteam/guest\n");
    assert_eq!(a.selected().unwrap().agent, "guest");
    type_keys(&mut a, "octvj");
    assert!(a.dialog.is_none());
    type_keys(&mut a, "oj7dc2a502\nc");
    assert!(a.dialog.is_none());
    type_keys(&mut a, "vLEAVE\n");
    assert!(!a.channels.iter().any(|c| c.name == "field-notes"));
}

#[test]
fn usernames_and_hosts_follow_channel_and_message_origin() {
    let mut app = App::default();
    for (w, h) in [(64, 20), (80, 24), (104, 30)] {
        let view = text(&render(&app, w, h, false));
        assert!(view.contains("@infra · alex@dev-mac"), "{view}");
        assert!(view.contains("@owner · maya@studio"), "{view}");
    }
    app.channels[0]
        .endpoints
        .insert("owner".into(), "maya@laptop".into());
    let view = text(&render(&app, 104, 30, true));
    assert!(view.contains("@owner · maya@studio") && view.contains("@owner · maya@laptop"));
    app.handle(Down);
    let view = text(&render(&app, 80, 24, true));
    assert!(view.contains("@owner · alex@dev-mac"));
    assert!(!view.contains("maya@studio"));
}

#[test]
fn roster_pages_and_confirmation_identify_participants() {
    let mut app = App::default();
    type_keys(&mut app, "jcleanroom/pilot\nbaguest\ni");
    let view = text(&render(&app, 64, 20, false));
    assert!(
        view.contains("@pilot · alex@dev-mac") && view.contains("@validator · sam@build-01"),
        "{view}"
    );
    app.handle(Right);
    assert!(text(&render(&app, 64, 20, false)).contains("@guest · guest@demo-05"));
    type_keys(&mut app, "itvalidator\n");
    let view = text(&render(&app, 80, 24, false));
    assert!(
        view.contains("@infra · alex@dev-mac") && view.contains("@validator · sam@build-01"),
        "{view}"
    );
    type_keys(&mut app, "\x1bcowner\n");
    assert!(text(&render(&app, 80, 24, true)).contains("@owner · maya@studio"));
}
