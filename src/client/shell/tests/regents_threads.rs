//! Regents threads in the client shell: the agents section lists the threads
//! of the focused workspace grouped by channel, a click opens a thread as a
//! popup, and a click outside a thread popup closes it (ticket #11).

use super::*;
use crate::api::schema::{AgentCliKind, AgentStatus, Method, ThreadInfo, ThreadState};
use crossterm::event::{MouseButton, MouseEventKind};

fn thread(id: &str, agent: &str, channel: &str, state: ThreadState) -> ThreadInfo {
    ThreadInfo {
        id: id.into(),
        agent: agent.into(),
        cli: AgentCliKind::Claude,
        origin: Default::default(),
        channel: Some(channel.into()),
        origin_message_id: Some(1),
        opener_thread_id: None,
        depth: 0,
        isolation: None,
        worktree_path: None,
        state,
        agent_status: None,
        end_reason: None,
        session_id: None,
        turn: 0,
        queue_position: None,
        pane_id: None,
        created_at: "2026-11-27T18:04:05Z".into(),
        updated_at: "2026-11-27T18:04:05Z".into(),
    }
}

fn state_with_threads(threads: Vec<ThreadInfo>, surface: PaneSurfaceFrame) -> ClientShellState {
    let mut projected = snapshot();
    projected.workspaces[0].threads = threads;
    projected.thread_popup = surface.popup.is_some();
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface);
    state
}

fn sidebar_lines(state: &mut ClientShellState) -> Vec<String> {
    let frame = state.compose(106, 30).expect("composed frame");
    frame
        .cells
        .chunks(frame.width as usize)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
                .chars()
                .take_while(|ch| *ch != '│')
                .collect::<String>()
        })
        .collect()
}

/// A press and a release at the same cell.
fn click(state: &mut ClientShellState, column: u16, row: u16) -> ClientShellInput {
    let event = |kind| {
        crate::raw_input::RawInputEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        })
    };
    state.handle_raw_events(vec![
        event(MouseEventKind::Down(MouseButton::Left)),
        event(MouseEventKind::Up(MouseButton::Left)),
    ])
}

fn endpoint_methods(outcome: &ClientShellInput) -> Vec<&Method> {
    outcome
        .actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => Some(&request.method),
            _ => None,
        })
        .collect()
}

#[test]
fn threads_list_under_their_channel_with_their_live_state() {
    let working = ThreadInfo {
        agent_status: Some(AgentStatus::Working),
        ..thread("t3", "reviewer", "geral", ThreadState::Active)
    };
    let mut state = state_with_threads(
        vec![
            working,
            thread("t2", "chief", "deploy", ThreadState::Active),
            thread("t1", "chief", "geral", ThreadState::Done),
        ],
        surface(),
    );

    let lines = sidebar_lines(&mut state);

    let row = |text: &str| {
        lines
            .iter()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("no {text} row: {lines:#?}"))
    };
    let geral = row("#geral");
    let deploy = row("#deploy");
    assert!(lines[row("@reviewer t3")].contains("working"), "{lines:#?}");
    assert!(lines[row("@chief t1")].contains("done"), "{lines:#?}");
    assert!(lines[row("@chief t2")].contains("idle"), "{lines:#?}");
    assert_eq!(
        [row("@reviewer t3"), row("@chief t1")],
        [geral + 1, geral + 2],
        "{lines:#?}"
    );
    assert_eq!(row("@chief t2"), deploy + 1, "{lines:#?}");
    assert!(geral < deploy, "the newest thread's channel is first");
}

#[test]
fn a_click_on_a_thread_asks_the_server_to_open_it() {
    let mut state = state_with_threads(
        vec![thread("t1", "chief", "geral", ThreadState::Done)],
        surface(),
    );
    sidebar_lines(&mut state);
    let (rect, _, _) = state.hits.threads.first().cloned().expect("a thread hit");

    let outcome = click(&mut state, rect.x, rect.y);

    assert_eq!(
        endpoint_methods(&outcome),
        [&Method::ThreadOpen(crate::api::schema::ThreadOpenParams {
            workspace_id: Some("ws_1".into()),
            thread_id: "t1".into(),
        })]
    );
}

#[test]
fn a_click_outside_a_thread_popup_closes_it_and_inside_does_not() {
    let mut state = state_with_threads(
        vec![thread("t1", "chief", "geral", ThreadState::Active)],
        surface_with_popup(),
    );
    sidebar_lines(&mut state);
    let popup = state.hits.popup.clone().expect("a popup hit");

    let inside = click(&mut state, popup.inner_rect.x, popup.inner_rect.y);
    let outside = click(&mut state, 0, 0);

    assert!(!endpoint_methods(&inside)
        .iter()
        .any(|method| matches!(method, Method::PopupClose(_))));
    assert!(matches!(
        endpoint_methods(&outside).as_slice(),
        [Method::PopupClose(_)]
    ));
}

#[test]
fn a_click_outside_another_popup_keeps_it() {
    let mut state = state_with_threads(Vec::new(), surface_with_popup());
    if let Some(snapshot) = state.snapshot.as_deref() {
        let mut projected = snapshot.clone();
        projected.thread_popup = false;
        state.set_snapshot(Box::new(projected));
    }
    sidebar_lines(&mut state);

    let outside = click(&mut state, 0, 0);

    assert!(endpoint_methods(&outside).is_empty());
}

#[test]
fn a_blocked_thread_stands_out_in_the_index_until_it_works_again() {
    let agent_color = |status| {
        let mut state = state_with_threads(
            vec![ThreadInfo {
                agent_status: Some(status),
                ..thread("t1", "chief", "geral", ThreadState::Active)
            }],
            surface(),
        );
        let frame = state.compose(106, 30).expect("composed frame");
        let width = frame.width as usize;
        let lines = sidebar_lines(&mut state);
        let y = lines
            .iter()
            .position(|line| line.contains("@chief t1"))
            .unwrap_or_else(|| panic!("{lines:#?}"));
        let x = lines[y].chars().position(|ch| ch == '@').unwrap();
        frame.cells[y * width + x].fg
    };

    let blocked = agent_color(AgentStatus::Blocked);
    let working = agent_color(AgentStatus::Working);
    let idle = agent_color(AgentStatus::Idle);

    assert_ne!(blocked, working);
    assert_eq!(working, idle, "only a block changes the agent color");
}

#[test]
fn a_queued_thread_shows_its_place_and_that_the_queue_waits_for_an_approval() {
    let queued = |id: &str, position| ThreadInfo {
        queue_position: Some(position),
        ..thread(id, "reviewer", "geral", ThreadState::Queued)
    };
    let mut waiting = state_with_threads(
        vec![
            queued("t3", 2),
            queued("t2", 1),
            thread("t1", "chief", "geral", ThreadState::Active),
        ],
        surface(),
    );
    let lines = sidebar_lines(&mut waiting);
    let line = |lines: &[String], text: &str| {
        lines
            .iter()
            .find(|line| line.contains(text))
            .cloned()
            .unwrap_or_else(|| panic!("no {text} row: {lines:#?}"))
    };
    assert!(
        line(&lines, "@reviewer t2").contains("queue 1"),
        "{lines:#?}"
    );
    assert!(
        line(&lines, "@reviewer t3").contains("queue 2"),
        "{lines:#?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("approval")),
        "{lines:#?}"
    );

    let blocked = ThreadInfo {
        agent_status: Some(AgentStatus::Blocked),
        ..thread("t1", "chief", "geral", ThreadState::Active)
    };
    let mut blocked = state_with_threads(vec![queued("t2", 1), blocked], surface());
    let lines = sidebar_lines(&mut blocked);
    let note = lines
        .iter()
        .position(|line| line.contains("queue awaits approval"))
        .unwrap_or_else(|| panic!("no approval note: {lines:#?}"));
    let geral = lines
        .iter()
        .position(|line| line.contains("#geral"))
        .unwrap();
    assert_eq!(
        note + 1,
        geral,
        "the note comes before the threads: {lines:#?}"
    );
    assert!(
        line(&lines, "@reviewer t2").contains("queue 1"),
        "{lines:#?}"
    );
}

// critério 19.2 (ação no índice) e 19.3: only the resume action of an
// interrupted row asks for a resume; a click on the row only opens it.
#[test]
fn the_resume_action_of_an_interrupted_thread_asks_the_server_to_resume_it() {
    let mut state = state_with_threads(
        vec![
            thread("t2", "chief", "geral", ThreadState::Interrupted),
            thread("t1", "chief", "geral", ThreadState::Done),
        ],
        surface(),
    );
    let lines = sidebar_lines(&mut state);
    assert_eq!(state.hits.thread_resumes.len(), 1, "{lines:#?}");
    let (action, _, thread_id) = state.hits.thread_resumes[0].clone();
    assert_eq!(thread_id, "t2");
    // The whole row: the action must not cover the agent or the thread ID.
    assert_eq!(lines[action.y as usize].trim_end(), "   · @chief t2 resume");
    let row_text = &lines[action.y as usize];
    let start = row_text[..row_text.find("resume").unwrap()].chars().count();
    assert_eq!(
        (action.x as usize, action.width),
        (start, 6),
        "the action covers the word resume"
    );

    let resumed = click(&mut state, action.x, action.y);
    let (row, _, _) = state.hits.threads[0].clone();
    let opened = click(&mut state, row.x, row.y);

    let params = crate::api::schema::ThreadOpenParams {
        workspace_id: Some("ws_1".into()),
        thread_id: "t2".into(),
    };
    assert_eq!(
        endpoint_methods(&resumed),
        [&Method::ThreadResume(params.clone())]
    );
    assert_eq!(endpoint_methods(&opened), [&Method::ThreadOpen(params)]);
}

// critério 26.2: a direct conversation has no channel and lists in the
// "direct" group of the index.
#[test]
fn a_direct_conversation_lists_in_the_direct_group() {
    let direct = ThreadInfo {
        origin: crate::api::schema::ThreadOriginKind::Direct,
        channel: None,
        origin_message_id: None,
        ..thread("t2", "chief", "", ThreadState::Active)
    };
    let mut state = state_with_threads(
        vec![direct, thread("t1", "chief", "geral", ThreadState::Done)],
        surface(),
    );

    let lines = sidebar_lines(&mut state);

    let row = |text: &str| {
        lines
            .iter()
            .position(|line| line.trim() == text || line.contains(&format!("{text} ")))
            .unwrap_or_else(|| panic!("no {text} row: {lines:#?}"))
    };
    assert_eq!(row("@chief t2"), row("direct") + 1, "{lines:#?}");
    assert_eq!(row("@chief t1"), row("#geral") + 1, "{lines:#?}");
}

// critério 27.1 (ação no popup): the popup of a running thread has a pin
// action on its top border, and a click on it asks the server to pin the
// thread. A popup that shows no running thread has no pin action.
#[test]
fn the_pin_action_of_a_thread_popup_asks_the_server_to_pin_the_thread() {
    let params = crate::api::schema::ThreadOpenParams {
        workspace_id: Some("ws_1".into()),
        thread_id: "t1".into(),
    };
    let running = || vec![thread("t1", "chief", "geral", ThreadState::Active)];
    let mut state = state_with_threads(running(), surface_with_popup());
    let mut projected = state.snapshot.as_deref().unwrap().clone();
    projected.popup_thread = Some(params.clone());
    state.set_snapshot(Box::new(projected));

    let frame = state.compose(106, 30).expect("composed frame");
    let pin = state.hits.popup_pin;
    let popup = state.hits.popup.clone().expect("a popup hit");
    let text: String = (pin.x..pin.right())
        .map(|x| {
            frame.cells[usize::from(pin.y) * frame.width as usize + usize::from(x)]
                .symbol
                .as_str()
        })
        .collect();
    assert_eq!(text, " pin ");
    assert_eq!(pin.y, popup.rect.y, "the action is on the top border");
    let pinned = click(&mut state, pin.x + 1, pin.y);

    assert_eq!(endpoint_methods(&pinned), [&Method::ThreadPin(params)]);

    let mut other = state_with_threads(running(), surface_with_popup());
    other.compose(106, 30).expect("composed frame");
    assert_eq!(other.hits.popup_pin, Rect::default());
    let clicked = click(&mut other, pin.x + 1, pin.y);
    assert!(
        endpoint_methods(&clicked).is_empty(),
        "{:?}",
        clicked.actions
    );
}
