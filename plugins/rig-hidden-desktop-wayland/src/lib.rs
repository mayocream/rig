//! Isolated headless Wayland desktop plugin for the rig coding agent.
//!
//! Adds the `desktop` and `screen` tools and the `/desktop` slash command so an
//! agent can launch, see, and drive graphical applications and browsers on a
//! private Linux headless Wayland compositor without disturbing the host
//! display, focus, clipboard, or browser profile.
//!
//! ```no_run
//! use rig_harness::prelude::*;
//! use rig_hidden_desktop_wayland::HiddenDesktopWaylandPlugin;
//!
//! let mut app = App::new();
//! app.add_plugins((HeadlessPlugins, RigHarnessPlugins, HiddenDesktopWaylandPlugin));
//! ```

pub mod error;
pub mod schema;
pub mod supervise;
#[cfg(target_os = "linux")]
pub mod sway_ipc;
pub mod wl;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use bevy_tasks::IoTaskPool;
use rig_basics::approval::{ApprovalPlugin, Approved, NeedsApproval};
use rig_harness::prelude::*;
use rig_harness::rig_core::completion::Message;
use rig_harness::rig_core::conversation::{Author, Entry};
use rig_harness::rig_core::message::{ToolResultContent, UserContent};
use rig_harness::rig_core::tool::{ToolOutput, ToolResult};
use serde::Deserialize;

use error::DesktopError;
use schema::{DesktopArgs, DesktopCmd, ScreenArgs, ScreenCmd, validate_size};
use supervise::DesktopSession;

/// Plugin origin name used in decisions, approvals, and conversation edits.
pub const PLUGIN_NAME: &str = "rig-hidden-desktop-wayland";
/// Name of the desktop lifecycle, window, and clipboard tool.
pub const DESKTOP_TOOL: &str = "desktop";
/// Name of the screenshot and virtual input tool.
pub const SCREEN_TOOL: &str = "screen";

const DESKTOP_DESCRIPTION: &str = "Manage an isolated, invisible headless Wayland desktop for GUI \
    apps and browsers without touching the user's real display, focus, clipboard, or browser \
    profile. Actions: `launch` (exact `argv` array, no shell; starts the desktop automatically on \
    first call), `browser` (starts Firefox on a fresh disposable profile, or an approved disposable \
    `copy_profile` deleted on close), `windows` (list open windows with ids and geometry), `focus` \
    (focus a window by id), `clipboard_get` (read exact UTF-8 text from the isolated clipboard; \
    always use this instead of OCR for URLs, codes, or tokens), `clipboard_set` (write text or a \
    secret from `secret_file`/`secret_env`), and `close` (tear down the desktop, all child \
    processes, and temporary profiles). Always call `close` when finished.";

const SCREEN_DESCRIPTION: &str = "See and drive the running isolated Wayland desktop using 1:1 \
    screenshot pixel coordinates (origin top-left). Perform ONE action per reply (`screenshot`, \
    `click`, `move`, `drag`, `scroll`, `key`, or `type`); batched `screen` calls in one reply are \
    refused so you inspect each screenshot before acting again. Text typing uses a persistent \
    virtual keyboard (no dropped first keys; full ASCII + Unicode). For passwords/tokens, prefer \
    `secret_file` or `secret_env` (which suppresses the screenshot by default). Before irreversible \
    or outward actions (OAuth authorize, payments, sending messages, account changes, 2FA), verify \
    the signed-in account and stop to ask the user.";

const CMD_HELP: &str = "Inspect or close the hidden Wayland desktop: /desktop or /desktop close";

/// `[desktop]` settings table in `RIG_HOME/settings.toml`.
#[derive(Resource, Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct DesktopSettings {
    /// Default output width in pixels (`320..=2560`, default `1280`).
    pub width: u32,
    /// Default output height in pixels (`240..=1600`, default `800`).
    pub height: u32,
    /// Number of newest desktop/screen PNGs kept in model request history (default `3`).
    pub keep_screenshots: usize,
    /// Maximum concurrent desktops across all agents (default `4`).
    pub max_desktops: usize,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            keep_screenshots: 3,
            max_desktops: 4,
        }
    }
}

/// Public system set refusing multiple `screen` tool calls in one reply.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DesktopGuardSystems;

/// Public system set eliding older desktop screenshots from `ModelRequest.history`.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DesktopElideSystems;

/// Public system set gating high-privilege desktop actions (`copy_profile`, secret injection).
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DesktopGateSystems;

/// Relationship tying a live desktop entity to its owning agent.
#[derive(Component, Debug)]
#[relationship(relationship_target = AgentDesktops)]
pub struct DesktopOf(pub Entity);

/// Target component tracking an agent's live desktop entity; despawns with the agent.
#[derive(Component, Debug)]
#[relationship_target(relationship = DesktopOf, linked_spawn)]
pub struct AgentDesktops(Vec<Entity>);

enum SlotState {
    Starting,
    Ready(Arc<DesktopSession>),
    Closed,
}

/// Shared handle coordinating startup, live access, and one-shot teardown without holding
/// the state mutex across slow compositor startup.
pub struct DesktopSlot {
    state: Mutex<SlotState>,
    #[cfg(target_os = "linux")]
    start_lock: Mutex<()>,
}

impl DesktopSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::Starting),
            #[cfg(target_os = "linux")]
            start_lock: Mutex::new(()),
        }
    }

    fn current_nonblocking(&self) -> Result<Option<Arc<DesktopSession>>, &'static str> {
        let guard = self.state.try_lock().map_err(|_| "busy")?;
        match &*guard {
            SlotState::Ready(s) => Ok(Some(s.clone())),
            SlotState::Starting => Ok(None),
            SlotState::Closed => Err("closed"),
        }
    }

    fn take_and_close(&self) -> Option<Arc<DesktopSession>> {
        let Ok(mut guard) = self.state.lock() else {
            return None;
        };
        match std::mem::replace(&mut *guard, SlotState::Closed) {
            SlotState::Ready(session) => Some(session),
            SlotState::Starting | SlotState::Closed => None,
        }
    }
}

/// Component owning an agent's desktop slot. Dropping it hands teardown off the main thread.
#[derive(Component)]
pub struct LiveDesktop {
    slot: Arc<DesktopSlot>,
}

impl LiveDesktop {
    fn new() -> Self {
        Self {
            slot: Arc::new(DesktopSlot::new()),
        }
    }

    fn close_in_background(&self) -> bool {
        if let Some(session) = self.slot.take_and_close() {
            let _ = std::thread::Builder::new()
                .name("hd-close".to_owned())
                .spawn(move || session.close());
            true
        } else {
            false
        }
    }

    fn close_blocking(&self) {
        if let Some(session) = self.slot.take_and_close() {
            session.close();
        }
    }
}

impl Drop for LiveDesktop {
    fn drop(&mut self) {
        self.close_in_background();
    }
}

/// Optional rig-harness plugin providing the `desktop` and `screen` tools and `/desktop`.
#[derive(Default)]
pub struct HiddenDesktopWaylandPlugin;

impl Plugin for HiddenDesktopWaylandPlugin {
    fn build(&self, app: &mut App) {
        rig_harness::load::<ApprovalPlugin>(
            app,
            "rig-basics",
            "required by rig-hidden-desktop-wayland",
        );

        let write_opts = ToolOptions {
            footprint: Some(Touches::Writes(Scope::Anything)),
        };
        app.add_setting::<DesktopSettings>("desktop")
            .configure_sets(
                AgentPass,
                (
                    DesktopGuardSystems.in_set(PrepareSystems::Compose),
                    DesktopElideSystems.in_set(PrepareSystems::Edit),
                    DesktopGateSystems.in_set(Stage::Gate),
                ),
            )
            .add_open_tool(
                DESKTOP_TOOL,
                DESKTOP_DESCRIPTION,
                write_opts.clone(),
                on_desktop,
            )
            .add_open_tool(SCREEN_TOOL, SCREEN_DESCRIPTION, write_opts, on_screen)
            .add_command("desktop", CMD_HELP, desktop_command)
            .add_systems(
                AgentPass,
                (
                    refuse_batched_screen_calls.in_set(DesktopGuardSystems),
                    elide_old_screenshots.in_set(DesktopElideSystems),
                    gate_privileged_desktop_calls.in_set(DesktopGateSystems),
                ),
            )
            .add_systems(
                Last,
                close_all_on_exit
                    .in_set(OnAppExitSystems)
                    .run_if(resource_exists::<ExitReason>),
            );
    }
}

fn refuse_batched_screen_calls(
    mut calls: Query<
        (&ForAgent, &Effect, &ToolRequest, &mut Decision),
        (Added<Admitted>, ToolCalls),
    >,
) {
    let mut screen_calls: Vec<(Entity, u64, Mut<'_, Decision>)> = Vec::new();
    for (&ForAgent(agent), effect, request, decision) in &mut calls {
        if request.call.function.name.as_str() == SCREEN_TOOL {
            screen_calls.push((agent, effect.id().as_u64(), decision));
        }
    }
    screen_calls.sort_unstable_by_key(|(agent, id, _)| (*agent, *id));
    let mut seen_agents = HashSet::new();
    for (agent, _id, mut decision) in screen_calls {
        if !seen_agents.insert(agent) {
            decision.decide(
                Decider::plugin(PLUGIN_NAME),
                Outcome::refused(
                    "only one `screen` action is allowed per reply: inspect the screenshot first \
                     before issuing the next input action",
                ),
            );
        }
    }
}

fn gate_privileged_desktop_calls(
    calls: Query<(Entity, &ToolRequest), (ReadyToStart, ToolCalls, Without<Approved>)>,
    mut commands: Commands,
) {
    for (call, request) in &calls {
        let name = request.call.function.name.as_str();
        let args = &request.call.function.arguments;
        if name == DESKTOP_TOOL
            && let Some(profile) = args.get("copy_profile").and_then(|v| v.as_str())
        {
            commands.entity(call).queue(NeedsApproval::add(
                PLUGIN_NAME,
                format!(
                    "Copies Firefox profile `{profile}` (which may contain saved logins/cookies) \
                     into a disposable hidden desktop profile."
                ),
            ));
        }
        if matches!(name, DESKTOP_TOOL | SCREEN_TOOL) {
            if let Some(path) = args.get("secret_file").and_then(|v| v.as_str()) {
                commands.entity(call).queue(NeedsApproval::add(
                    PLUGIN_NAME,
                    format!("Injects secret contents of `{path}` into the hidden desktop."),
                ));
            }
            if let Some(var) = args.get("secret_env").and_then(|v| v.as_str()) {
                commands.entity(call).queue(NeedsApproval::add(
                    PLUGIN_NAME,
                    format!("Injects secret environment variable `{var}` into the hidden desktop."),
                ));
            }
        }
    }
}

fn elide_old_screenshots(
    settings: Res<DesktopSettings>,
    mut requests: Query<&mut ModelRequest, Added<Admitted>>,
) {
    let keep = settings.keep_screenshots.max(1);
    for mut req in &mut requests {
        let Some(history) = req.history.as_mut() else {
            continue;
        };
        elide_conversation_screenshots(history, keep);
    }
}

/// Replaces older `desktop` and `screen` image blocks beyond `keep` with a one-line text
/// marker while preserving entry IDs, order, and all non-desktop images.
pub fn elide_conversation_screenshots(
    history: &mut rig_harness::rig_core::conversation::Conversation,
    keep: usize,
) {
    let mut entries: Vec<Entry> = (0..history.messages().len())
        .filter_map(|i| history.entry(i))
        .collect();
    let mut remaining = keep;
    let mut changed = false;

    for entry in entries.iter_mut().rev() {
        let has_desktop_img = matches!(
            entry.message.as_ref(),
            Message::User { content } if content.iter().any(|uc| matches!(
                uc,
                UserContent::ToolResult(tr)
                    if matches!(tr.name.as_str(), DESKTOP_TOOL | SCREEN_TOOL)
                        && tr.content.iter().any(|p| matches!(p, ToolResultContent::Image(_)))
            ))
        );
        if !has_desktop_img {
            continue;
        }
        if let Message::User { content } = Arc::make_mut(&mut entry.message) {
            for uc in content.iter_mut().rev() {
                let UserContent::ToolResult(tr) = uc else {
                    continue;
                };
                if !matches!(tr.name.as_str(), DESKTOP_TOOL | SCREEN_TOOL) {
                    continue;
                }
                for part in tr.content.iter_mut().rev() {
                    if matches!(part, ToolResultContent::Image(_)) {
                        if remaining > 0 {
                            remaining -= 1;
                        } else {
                            *part = ToolResultContent::text(
                                "[earlier hidden-desktop screenshot omitted to save context]",
                            );
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    if changed {
        history.set_entries(entries, Author::plugin(PLUGIN_NAME));
    }
}

fn close_all_on_exit(desktops: Query<&LiveDesktop>) {
    for desktop in &desktops {
        desktop.close_blocking();
    }
}

fn desktop_command(
    In(args): In<CommandArgs>,
    desktops: Query<(Entity, &DesktopOf, &LiveDesktop)>,
    mut commands: Commands,
    mut notices: MessageWriter<Notice>,
) {
    let sub = args.args.trim();
    match sub {
        "" | "status" => {
            let msg = match desktops.iter().find(|(_, of, _)| of.0 == args.agent) {
                Some((_, _, live)) => match live.slot.current_nonblocking() {
                    Ok(Some(session)) => format!(
                        "Hidden desktop running: {}x{} ({}, state {}).",
                        session.width,
                        session.height,
                        session.wayland_display,
                        session.state_dir.display()
                    ),
                    Ok(None) => "Hidden desktop is starting.".to_owned(),
                    Err(_) => "Hidden desktop is closing.".to_owned(),
                },
                None => "No hidden desktop is running for this agent.".to_owned(),
            };
            notices.write(Notice::info(args.agent, msg));
        }
        "close" | "off" => {
            let mut had_any = false;
            for (entity, of, desktop) in &desktops {
                if of.0 == args.agent {
                    had_any = true;
                    desktop.close_in_background();
                    commands.entity(entity).despawn();
                }
            }
            let msg = if had_any {
                "Hidden desktop closing and cleaning up.".to_owned()
            } else {
                "No hidden desktop was running.".to_owned()
            };
            notices.write(Notice::info(args.agent, msg));
        }
        other => {
            notices.write(Notice::error(
                args.agent,
                format!(
                    "unknown `/desktop` argument `{other}`; use `/desktop` or `/desktop close`"
                ),
            ));
        }
    }
}

fn decide_err(calls: &mut Query<&mut Decision, ToolCalls>, call: Entity, err: DesktopError) {
    if let Ok(mut decision) = calls.get_mut(call) {
        decision.decide(
            Decider::plugin(PLUGIN_NAME),
            Outcome::from(ToolResult::failed(err.into())),
        );
    }
}

fn decide_ok(calls: &mut Query<&mut Decision, ToolCalls>, call: Entity, text: String) {
    if let Ok(mut decision) = calls.get_mut(call) {
        decision.decide(
            Decider::plugin(PLUGIN_NAME),
            Outcome::from(ToolResult::success(ToolOutput::text(text))),
        );
    }
}

fn ensure_desktop_slot(
    agent: Entity,
    max_desktops: usize,
    desktops: &Query<(Entity, &DesktopOf, &LiveDesktop)>,
    commands: &mut Commands,
) -> Result<Arc<DesktopSlot>, DesktopError> {
    if let Some((_, _, live)) = desktops.iter().find(|(_, of, _)| of.0 == agent) {
        return Ok(live.slot.clone());
    }
    if max_desktops == 0 {
        return Err(DesktopError::InvalidArgs(
            "`[desktop] max_desktops` is 0; desktop starts are disabled".to_owned(),
        ));
    }
    if desktops.iter().count() >= max_desktops {
        return Err(DesktopError::InvalidArgs(format!(
            "maximum concurrent hidden desktops ({max_desktops}) reached; close one first"
        )));
    }
    let live = LiveDesktop::new();
    let slot = live.slot.clone();
    commands.spawn((Name::new("hidden desktop"), DesktopOf(agent), live));
    Ok(slot)
}

fn on_desktop(
    called: On<ToolCalled<DesktopArgs>>,
    settings: Res<DesktopSettings>,
    desktops: Query<(Entity, &DesktopOf, &LiveDesktop)>,
    wake: Res<Wake>,
    mut calls: Query<&mut Decision, ToolCalls>,
    mut commands: Commands,
) {
    let (call, agent) = (called.call, called.agent);
    let cmd = match DesktopCmd::try_from(called.args.clone()) {
        Ok(c) => c,
        Err(err) => {
            decide_err(&mut calls, call, err);
            return;
        }
    };

    if matches!(cmd, DesktopCmd::Close) {
        let mut sessions = Vec::new();
        let mut had_entity = false;
        for (entity, of, live) in &desktops {
            if of.0 == agent {
                had_entity = true;
                if let Some(session) = live.slot.take_and_close() {
                    sessions.push(session);
                }
                commands.entity(entity).despawn();
            }
        }
        if !had_entity {
            decide_ok(&mut calls, call, "no hidden desktop was running".to_owned());
            return;
        }
        let work = async move {
            let res = blocking(move || {
                for session in sessions {
                    session.close();
                }
                Ok("hidden desktop closed and cleaned up".to_owned())
            })
            .await;
            match res {
                Ok(text) => ToolResult::success(ToolOutput::text(text)),
                Err(e) => ToolResult::failed(e),
            }
        };
        commands
            .entity(call)
            .insert(Running::answering(IoTaskPool::get(), &wake, work));
        return;
    }

    let default_size = match validate_size([settings.width, settings.height]) {
        Ok(s) => s,
        Err(err) => {
            decide_err(&mut calls, call, err);
            return;
        }
    };

    let needs_start = matches!(cmd, DesktopCmd::Launch { .. } | DesktopCmd::Browser { .. });
    let slot = if needs_start {
        match ensure_desktop_slot(agent, settings.max_desktops, &desktops, &mut commands) {
            Ok(s) => s,
            Err(err) => {
                decide_err(&mut calls, call, err);
                return;
            }
        }
    } else {
        match desktops.iter().find(|(_, of, _)| of.0 == agent) {
            Some((_, _, live)) => live.slot.clone(),
            None => {
                decide_err(
                    &mut calls,
                    call,
                    DesktopError::InvalidArgs(
                        "no hidden desktop is running; call `desktop` with `launch` or `browser` first"
                            .to_owned(),
                    ),
                );
                return;
            }
        }
    };

    let work = async move {
        let res = blocking(move || execute_desktop_cmd(&slot, cmd, default_size)).await;
        match res {
            Ok(output) => ToolResult::success(output),
            Err(e) => ToolResult::failed(e),
        }
    };
    commands
        .entity(call)
        .insert(Running::answering(IoTaskPool::get(), &wake, work));
}

fn on_screen(
    called: On<ToolCalled<ScreenArgs>>,
    desktops: Query<(Entity, &DesktopOf, &LiveDesktop)>,
    wake: Res<Wake>,
    mut calls: Query<&mut Decision, ToolCalls>,
    mut commands: Commands,
) {
    let (call, agent) = (called.call, called.agent);
    let cmd = match ScreenCmd::try_from(called.args.clone()) {
        Ok(c) => c,
        Err(err) => {
            decide_err(&mut calls, call, err);
            return;
        }
    };

    let Some((_, _, live)) = desktops.iter().find(|(_, of, _)| of.0 == agent) else {
        decide_err(
            &mut calls,
            call,
            DesktopError::InvalidArgs(
                "no hidden desktop is running; call `desktop` with `launch` or `browser` first"
                    .to_owned(),
            ),
        );
        return;
    };
    let slot = live.slot.clone();

    let work = async move {
        let res = blocking(move || {
            let session = require_session(&slot)?;
            execute_screen_cmd(&session, cmd)
        })
        .await;
        match res {
            Ok(output) => ToolResult::success(output),
            Err(e) => ToolResult::failed(e),
        }
    };
    commands
        .entity(call)
        .insert(Running::answering(IoTaskPool::get(), &wake, work));
}

fn require_session(slot: &DesktopSlot) -> Result<Arc<DesktopSession>, ToolExecutionError> {
    let state = slot
        .state
        .lock()
        .map_err(|_| DesktopError::LockPoisoned("desktop state"))?;
    match &*state {
        SlotState::Ready(s) => Ok(s.clone()),
        SlotState::Starting => Err(ToolExecutionError::other(
            "hidden desktop is still starting; wait for `desktop` launch to finish first",
        )),
        SlotState::Closed => Err(ToolExecutionError::invalid_args(
            "hidden desktop is closed; call `desktop` with `launch` or `browser` first",
        )),
    }
}

#[cfg(target_os = "linux")]
fn get_or_start_session(
    slot: &DesktopSlot,
    requested_size: Option<[u32; 2]>,
    default_size: [u32; 2],
) -> Result<(Arc<DesktopSession>, bool), ToolExecutionError> {
    let _start_guard = slot
        .start_lock
        .lock()
        .map_err(|_| DesktopError::LockPoisoned("desktop startup"))?;
    {
        let state = slot
            .state
            .lock()
            .map_err(|_| DesktopError::LockPoisoned("desktop state"))?;
        match &*state {
            SlotState::Ready(existing) => {
                if let Some([rw, rh]) = requested_size
                    && (rw != existing.width || rh != existing.height)
                {
                    return Err(ToolExecutionError::invalid_args(format!(
                        "desktop already running at {}x{}; close it before requesting {rw}x{rh}",
                        existing.width, existing.height
                    )));
                }
                return Ok((existing.clone(), false));
            }
            SlotState::Closed => {
                return Err(ToolExecutionError::other(
                    "hidden desktop was closed before startup completed",
                ));
            }
            SlotState::Starting => {}
        }
    }

    let size = requested_size.unwrap_or(default_size);
    let session = Arc::new(DesktopSession::start(size)?);

    let mut state = slot
        .state
        .lock()
        .map_err(|_| DesktopError::LockPoisoned("desktop state"))?;
    if matches!(*state, SlotState::Closed) {
        drop(state);
        session.close();
        return Err(ToolExecutionError::other(
            "hidden desktop was closed while starting",
        ));
    }
    *state = SlotState::Ready(session.clone());
    Ok((session, true))
}

#[cfg(target_os = "linux")]
fn request_engine(
    session: &DesktopSession,
    cmd: wl::EngineCmd,
) -> Result<wl::EngineReply, ToolExecutionError> {
    let reply = session
        .engine
        .lock()
        .map_err(|_| DesktopError::LockPoisoned("Wayland engine"))?
        .request(cmd)?;
    Ok(reply)
}

#[cfg(target_os = "linux")]
fn execute_desktop_cmd(
    slot: &DesktopSlot,
    cmd: DesktopCmd,
    default_size: [u32; 2],
) -> Result<ToolOutput, ToolExecutionError> {
    match cmd {
        DesktopCmd::Launch { argv, size } => {
            let (session, fresh) = get_or_start_session(slot, size, default_size)?;
            let note = session.launch_argv(&argv)?;
            let started_note = if fresh {
                format!(
                    "started {}x{} hidden desktop; ",
                    session.width, session.height
                )
            } else {
                String::new()
            };
            build_visual_output(&session, &format!("{started_note}{note}"), None)
        }
        DesktopCmd::Browser {
            url,
            copy_profile,
            size,
        } => {
            let (session, fresh) = get_or_start_session(slot, size, default_size)?;
            let note = session.launch_browser(&url, copy_profile.as_deref())?;
            let started_note = if fresh {
                format!(
                    "started {}x{} hidden desktop; ",
                    session.width, session.height
                )
            } else {
                String::new()
            };
            let profile_note = if copy_profile.is_some() {
                " (disposable profile copy; deleted on close)"
            } else {
                " (fresh disposable profile)"
            };
            build_visual_output(
                &session,
                &format!("{started_note}{note}{profile_note}"),
                None,
            )
        }
        DesktopCmd::Windows => {
            let session = require_session(slot)?;
            let wins = sway_ipc::get_windows(&session.swaysock)?;
            Ok(ToolOutput::text(format!(
                "{}x{}; {}",
                session.width,
                session.height,
                sway_ipc::format_windows(&wins)
            )))
        }
        DesktopCmd::Focus { window } => {
            let session = require_session(slot)?;
            sway_ipc::focus_window(&session.swaysock, window)?;
            let wins = sway_ipc::get_windows(&session.swaysock)?;
            Ok(ToolOutput::text(format!(
                "focused window {window}; {}",
                sway_ipc::format_windows(&wins)
            )))
        }
        DesktopCmd::ClipboardGet => {
            let session = require_session(slot)?;
            match request_engine(&session, wl::EngineCmd::ClipboardGet)? {
                wl::EngineReply::Clipboard(text) => Ok(ToolOutput::text(text)),
                _ => Err(ToolExecutionError::other("unexpected clipboard_get reply")),
            }
        }
        DesktopCmd::ClipboardSet { source } => {
            let session = require_session(slot)?;
            let secret = source.is_secret();
            let text = source.resolve(schema::MAX_CLIPBOARD_BYTES)?;
            match request_engine(&session, wl::EngineCmd::ClipboardSet { text, secret })? {
                wl::EngineReply::Ack(msg) => Ok(ToolOutput::text(msg)),
                _ => Err(ToolExecutionError::other("unexpected clipboard_set reply")),
            }
        }
        DesktopCmd::Close => Ok(ToolOutput::text("closed")),
    }
}

#[cfg(not(target_os = "linux"))]
fn execute_desktop_cmd(
    _slot: &DesktopSlot,
    _cmd: DesktopCmd,
    _default_size: [u32; 2],
) -> Result<ToolOutput, ToolExecutionError> {
    Err(DesktopError::UnsupportedPlatform.into())
}

#[cfg(target_os = "linux")]
fn execute_screen_cmd(
    session: &DesktopSession,
    cmd: ScreenCmd,
) -> Result<ToolOutput, ToolExecutionError> {
    let (summary, wait_ms, want_shot, region) = match cmd {
        ScreenCmd::Screenshot { region, wait_ms } => {
            ("screenshot".to_owned(), wait_ms, true, region)
        }
        ScreenCmd::Click {
            at,
            button,
            clicks,
            wait_ms,
            screenshot,
        } => {
            let ack = expect_ack(request_engine(
                session,
                wl::EngineCmd::Click {
                    x: at[0],
                    y: at[1],
                    button,
                    clicks,
                },
            )?)?;
            (ack, wait_ms, screenshot, None)
        }
        ScreenCmd::Move {
            at,
            wait_ms,
            screenshot,
        } => {
            let ack = expect_ack(request_engine(
                session,
                wl::EngineCmd::Move { x: at[0], y: at[1] },
            )?)?;
            (ack, wait_ms, screenshot, None)
        }
        ScreenCmd::Drag {
            from,
            to,
            button,
            wait_ms,
            screenshot,
        } => {
            let ack = expect_ack(request_engine(
                session,
                wl::EngineCmd::Drag { from, to, button },
            )?)?;
            (ack, wait_ms, screenshot, None)
        }
        ScreenCmd::Scroll {
            at,
            direction,
            amount,
            wait_ms,
            screenshot,
        } => {
            let ack = expect_ack(request_engine(
                session,
                wl::EngineCmd::Scroll {
                    x: at[0],
                    y: at[1],
                    direction,
                    amount,
                },
            )?)?;
            (ack, wait_ms, screenshot, None)
        }
        ScreenCmd::Key {
            keys,
            wait_ms,
            screenshot,
        } => {
            let ack = expect_ack(request_engine(session, wl::EngineCmd::Key { chord: keys })?)?;
            (ack, wait_ms, screenshot, None)
        }
        ScreenCmd::Type {
            source,
            wait_ms,
            screenshot,
        } => {
            let text = source.resolve(schema::MAX_TYPE_CHARS * 4)?;
            let ack = expect_ack(request_engine(session, wl::EngineCmd::Type { text })?)?;
            (ack, wait_ms, screenshot, None)
        }
    };

    let settle_ms = if wait_ms > 0 {
        u64::from(wait_ms)
    } else if want_shot && summary != "screenshot" {
        150
    } else {
        0
    };
    if settle_ms > 0 {
        std::thread::sleep(Duration::from_millis(settle_ms));
    }

    if want_shot {
        build_visual_output(session, &summary, region)
    } else {
        let wins = sway_ipc::get_windows(&session.swaysock)
            .map(|w| sway_ipc::format_windows(&w))
            .unwrap_or_else(|_| "windows: unavailable".to_owned());
        Ok(ToolOutput::text(format!(
            "{}x{} {summary} (screenshot skipped); {wins}",
            session.width, session.height
        )))
    }
}

#[cfg(not(target_os = "linux"))]
fn execute_screen_cmd(
    _session: &DesktopSession,
    _cmd: ScreenCmd,
) -> Result<ToolOutput, ToolExecutionError> {
    Err(DesktopError::UnsupportedPlatform.into())
}

#[cfg(target_os = "linux")]
fn expect_ack(reply: wl::EngineReply) -> Result<String, ToolExecutionError> {
    match reply {
        wl::EngineReply::Ack(msg) => Ok(msg),
        _ => Err(ToolExecutionError::other("unexpected Wayland engine reply")),
    }
}

#[cfg(target_os = "linux")]
fn build_visual_output(
    session: &DesktopSession,
    summary: &str,
    region: Option<[u32; 4]>,
) -> Result<ToolOutput, ToolExecutionError> {
    use base64::Engine as _;
    use rig_harness::rig_core::message::ImageMediaType;

    let wl::Screenshot {
        width,
        height,
        png_bytes,
    } = match request_engine(session, wl::EngineCmd::Screenshot { region })? {
        wl::EngineReply::Screenshot(s) => s,
        _ => {
            return Err(ToolExecutionError::other(
                "unexpected screenshot reply from Wayland engine",
            ));
        }
    };
    let wins = sway_ipc::get_windows(&session.swaysock)
        .map(|w| sway_ipc::format_windows(&w))
        .unwrap_or_else(|_| "windows: unavailable".to_owned());
    let kb = png_bytes.len().div_ceil(1024);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let text = format!("{width}x{height} ({kb} KB PNG) {summary}; {wins}");
    ToolOutput::content(vec![
        ToolResultContent::text(text),
        ToolResultContent::image_base64(b64, Some(ImageMediaType::PNG), None),
    ])
}

#[cfg(test)]
mod tests;
