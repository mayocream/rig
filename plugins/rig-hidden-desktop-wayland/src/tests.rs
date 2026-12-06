//! Contract and invariant tests for `rig-hidden-desktop-wayland`.

use std::path::Path;

use rig_harness::prelude::*;
use rig_harness::rig_core::completion::Message;
use rig_harness::rig_core::conversation::Conversation;
use rig_harness::rig_core::effect::Answered;
use rig_harness::rig_core::message::{
    CallId, ImageMediaType, ToolCall, ToolFunction, ToolName, ToolResult as MsgToolResult,
    ToolResultContent, UserContent,
};
use rig_harness::rig_ecs::session_log::SessionStore;
use rig_harness::rig_memory::MemoryStore;

use crate::schema::{
    DesktopAction, DesktopArgs, DesktopCmd, ScreenAction, ScreenArgs, ScreenCmd,
    validate_browser_url,
};
use crate::supervise::{build_allowlist_env, is_firefox_program, scope_glob};
use crate::wl::keymap::{KeymapState, MOD_CTRL, MOD_SHIFT, parse_chord};
use crate::{
    DESKTOP_TOOL, HiddenDesktopWaylandPlugin, SCREEN_TOOL, elide_conversation_screenshots,
};

#[test]
fn keymap_handles_ascii_and_over_65_distinct_unicode_chars_within_u8_limit() {
    let mut km = KeymapState::new();
    for cp in 0x0400u32..0x0446u32 {
        let Some(ch) = char::from_u32(cp) else {
            continue;
        };
        let stroke = km.plan_char(ch);
        assert!(
            stroke.evdev + 8 <= 255,
            "XKB keycode must fit in u8: {}",
            stroke.evdev + 8
        );
        assert!(stroke.evdev >= 183, "dynamic slot must stay in 183..=247");
    }
    let map = km.render_xkb_keymap();
    assert!(map.ends_with('\0'), "XKB keymap must be NUL-terminated");
    assert!(map.contains("modifier_map Shift"));
    assert!(map.contains("modifier_map Control"));
    assert!(KeymapState::validate_text("bad\x07bell").is_err());
}

#[test]
fn chord_parser_accepts_known_and_refuses_unknown() {
    let ctrl_l = parse_chord("ctrl+l");
    assert!(ctrl_l.as_ref().is_ok_and(|s| s.mods == MOD_CTRL));
    let ctrl_shift_t = parse_chord("Ctrl+Shift+t");
    assert!(
        ctrl_shift_t
            .as_ref()
            .is_ok_and(|s| s.mods == (MOD_CTRL | MOD_SHIFT))
    );
    let ret = parse_chord("Return");
    assert!(ret.as_ref().is_ok_and(|s| s.mods == 0));

    assert!(parse_chord("").is_err());
    assert!(parse_chord("hyper+x").is_err());
    assert!(parse_chord("ctrl+NonExistentKey").is_err());
}

#[test]
fn schema_validation_enforces_contracts_url_safety_and_secret_defaults() {
    let bad_launch = DesktopArgs {
        action: DesktopAction::Launch,
        argv: None,
        url: None,
        copy_profile: None,
        window: None,
        text: None,
        secret_file: None,
        secret_env: None,
        size: None,
    };
    assert!(DesktopCmd::try_from(bad_launch).is_err());

    assert!(validate_browser_url("--marionette").is_err());
    assert!(validate_browser_url("--profile=/home/user/.mozilla").is_err());
    assert!(validate_browser_url("javascript:alert(1)").is_err());
    assert!(validate_browser_url("https://example.com/a b").is_err());
    assert!(validate_browser_url("https://example.com/ok").is_ok());
    assert!(validate_browser_url("about:blank").is_ok());

    let bad_prof = DesktopArgs {
        action: DesktopAction::Browser,
        argv: None,
        url: None,
        copy_profile: Some("relative/path".to_owned()),
        window: None,
        text: None,
        secret_file: None,
        secret_env: None,
        size: None,
    };
    assert!(DesktopCmd::try_from(bad_prof).is_err());

    let secret_type = ScreenArgs {
        action: ScreenAction::Type,
        at: None,
        to: None,
        button: None,
        clicks: None,
        direction: None,
        amount: None,
        keys: None,
        text: None,
        secret_file: Some("/run/secrets/token".to_owned()),
        secret_env: None,
        wait_ms: None,
        region: None,
        screenshot: None,
    };
    assert!(matches!(
        ScreenCmd::try_from(secret_type),
        Ok(ScreenCmd::Type {
            screenshot: false,
            ..
        })
    ));

    let normal_type = ScreenArgs {
        action: ScreenAction::Type,
        at: None,
        to: None,
        button: None,
        clicks: None,
        direction: None,
        amount: None,
        keys: None,
        text: Some("hello".to_owned()),
        secret_file: None,
        secret_env: None,
        wait_ms: None,
        region: None,
        screenshot: None,
    };
    assert!(matches!(
        ScreenCmd::try_from(normal_type),
        Ok(ScreenCmd::Type {
            screenshot: true,
            ..
        })
    ));
}

#[test]
fn allowlist_env_excludes_host_vars_and_scope_glob_avoids_prefix_collision() {
    let env = build_allowlist_env(
        Path::new("/cache/hd/1"),
        Path::new("/cache/hd/1/rt"),
        Path::new("/cache/hd/1/rt/sway.sock"),
        Some("wayland-1"),
        Some("unix:path=/tmp/dbus-priv"),
    );
    assert_eq!(
        env.get("WAYLAND_DISPLAY").map(String::as_str),
        Some("wayland-1")
    );
    assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
    assert_eq!(env.get("MOZ_ENABLE_WAYLAND").map(String::as_str), Some("1"));
    assert!(!env.contains_key("DISPLAY"));
    assert!(!env.contains_key("SSH_AUTH_SOCK"));
    assert!(!env.contains_key("HYPRLAND_INSTANCE_SIGNATURE"));

    assert!(is_firefox_program("firefox"));
    assert!(is_firefox_program("/usr/bin/firefox-esr"));
    assert!(!is_firefox_program("foot"));

    assert_eq!(scope_glob("rig-hd-99-1"), "rig-hd-99-1-*");
    assert!(!"rig-hd-99-10-compositor.scope".starts_with("rig-hd-99-1-"));
}

#[cfg(target_os = "linux")]
#[test]
fn copied_firefox_profile_strips_symlinks_before_writing_prefs() {
    use std::os::unix::fs::symlink;

    use crate::supervise::prepare_copied_firefox_profile;

    let base = rig_harness_test_support::scratch_dir("rig-hd-profile-symlink");
    let src = base.join("src-profile");
    let dst = base.join("dst-profile");
    let sentinel = base.join("host-sentinel.js");
    assert!(std::fs::create_dir_all(&src).is_ok());
    assert!(std::fs::write(&sentinel, "ORIGINAL").is_ok());
    assert!(symlink(&sentinel, src.join("user.js")).is_ok());

    assert!(prepare_copied_firefox_profile(&src, &dst).is_ok());
    assert_eq!(
        std::fs::read_to_string(&sentinel).ok().as_deref(),
        Some("ORIGINAL"),
        "copied profile must never write through symlink to host sentinel"
    );
    assert!(
        std::fs::symlink_metadata(dst.join("user.js"))
            .is_ok_and(|meta| !meta.file_type().is_symlink())
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn screenshot_elision_keeps_newest_n_and_preserves_other_tools() {
    let img_msg = |tool: &str, id: &str| -> Option<Message> {
        let name = ToolName::new(tool).ok()?;
        Some(Message::User {
            content: vec![UserContent::ToolResult(MsgToolResult {
                call: CallId::from_wire(id),
                name,
                content: vec![
                    ToolResultContent::text(format!("shot {id}")),
                    ToolResultContent::image_base64(
                        "AAAA".to_owned(),
                        Some(ImageMediaType::PNG),
                        None,
                    ),
                ],
                is_error: false,
            })],
        })
    };

    let msgs: Vec<Message> = [
        img_msg(DESKTOP_TOOL, "c1"),
        img_msg("read", "c2"),
        img_msg(SCREEN_TOOL, "c3"),
        img_msg(SCREEN_TOOL, "c4"),
        img_msg(SCREEN_TOOL, "c5"),
    ]
    .into_iter()
    .flatten()
    .collect();
    assert_eq!(msgs.len(), 5);
    let mut conv = Conversation::from_messages(msgs);

    elide_conversation_screenshots(&mut conv, 2);

    let has_img = |idx: usize| -> bool {
        let Some(msg) = conv.messages().get(idx) else {
            return false;
        };
        let Message::User { content } = msg.as_ref() else {
            return false;
        };
        let Some(UserContent::ToolResult(tr)) = content.first() else {
            return false;
        };
        tr.content
            .iter()
            .any(|p| matches!(p, ToolResultContent::Image(_)))
    };

    assert!(!has_img(0), "oldest desktop screenshot should be elided");
    assert!(has_img(1), "read tool image must be untouched");
    assert!(!has_img(2), "second-oldest screen shot should be elided");
    assert!(has_img(3), "second-newest screen shot kept");
    assert!(has_img(4), "newest screen shot kept");
}

#[test]
fn ecs_batch_guard_privileged_approval_fail_closed_and_zero_stage_conflicts() {
    let mut app = App::new();
    app.insert_resource(SessionStore::new(MemoryStore::default()))
        .add_plugins((AgentPlugin, SessionLogPlugin, HiddenDesktopWaylandPlugin));
    app.finish();
    app.update();

    let conflicts = rig_harness::stage_conflicts(app.world_mut());
    assert!(
        conflicts.is_empty(),
        "stage conflicts:\n{}",
        conflicts.join("\n")
    );

    let world = app.world_mut();
    let agent = world
        .query_filtered::<Entity, With<Agent>>()
        .single(world)
        .unwrap_or(Entity::PLACEHOLDER);
    assert_ne!(agent, Entity::PLACEHOLDER);

    let screen_name = ToolName::new(SCREEN_TOOL);
    assert!(screen_name.is_ok(), "valid screen tool name");
    if let Ok(screen_name) = screen_name {
        let mk_screen = |id: &str| {
            let call = ToolCall::from_wire(
                id,
                ToolFunction::new(
                    screen_name.clone(),
                    serde_json::json!({ "action": "screenshot" }),
                ),
            );
            ToolRequest { call }
        };
        let first = app
            .world_mut()
            .spawn((mk_screen("s1"), ForAgent(agent)))
            .id();
        let second = app
            .world_mut()
            .spawn((mk_screen("s2"), ForAgent(agent)))
            .id();
        app.update();

        let r2 = app
            .world()
            .get::<Outcome>(second)
            .and_then(|o| o.0.as_ref().err())
            .map(ToString::to_string);
        assert!(
            r2.as_deref()
                .is_some_and(|why| why.contains("only one `screen` action")),
            "second screen call must be refused by batch guard, got: {r2:?}"
        );

        let first_text = app.world().get::<Outcome>(first).and_then(|o| match &o.0 {
            Ok(Answered::ToolResult { result }) => result.output().as_text().map(str::to_owned),
            _ => None,
        });
        assert!(
            first_text
                .as_deref()
                .is_some_and(|s| s.contains("no hidden desktop is running")),
            "first screen call should reach observer, got: {first_text:?}"
        );
    }

    let desktop_name = ToolName::new(DESKTOP_TOOL);
    assert!(desktop_name.is_ok(), "valid desktop tool name");
    if let Ok(desktop_name) = desktop_name {
        let priv_call = {
            let call = ToolCall::from_wire(
                "p1",
                ToolFunction::new(
                    desktop_name,
                    serde_json::json!({ "action": "clipboard_set", "secret_env": "HOME" }),
                ),
            );
            app.world_mut()
                .spawn((ToolRequest { call }, ForAgent(agent)))
                .id()
        };
        app.update();
        let op = app.world().get::<Outcome>(priv_call);
        assert!(
            op.and_then(|o| o.0.as_ref().err()).is_some(),
            "privileged secret_env call must fail closed without an answerer, got: {op:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local headless sway, foot, wl-copy, and wl-paste"]
fn live_wayland_desktop_roundtrip_input_unicode_screenshot_clipboard_and_teardown() {
    use std::process::Command;

    use rig_harness::rig_tools::process::{Process, Spawn};

    use crate::schema::MouseButton;
    use crate::supervise::DesktopSession;
    use crate::sway_ipc;
    use crate::wl::{EngineCmd, EngineReply};

    let started = DesktopSession::start([1280, 800]);
    assert!(started.is_ok(), "failed to start headless sway desktop");
    let Ok(session) = started else {
        return;
    };
    let state_dir = session.state_dir.clone();
    let capture_file = state_dir.join("typed.txt");

    let launch_msg = session.launch_argv(&[
        "foot".to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        format!(
            "IFS= read -r line; printf '%s' \"$line\" > '{}'; sleep 2",
            capture_file.display()
        ),
    ]);
    assert!(
        launch_msg
            .as_ref()
            .is_ok_and(|msg| msg.contains("window appeared")),
        "{launch_msg:?}"
    );

    let windows = sway_ipc::get_windows(&session.swaysock);
    assert!(windows.as_ref().is_ok_and(|w| !w.is_empty()));

    let shot_reply = session
        .engine
        .lock()
        .ok()
        .and_then(|eng| eng.request(EngineCmd::Screenshot { region: None }).ok());
    let valid_png = matches!(
        shot_reply,
        Some(EngineReply::Screenshot(ref s))
            if s.width == 1280
                && s.height == 800
                && s.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    );
    assert!(valid_png, "expected valid 1280x800 PNG screenshot");

    let clicked = session.engine.lock().ok().and_then(|eng| {
        eng.request(EngineCmd::Click {
            x: 640,
            y: 400,
            button: MouseButton::Left,
            clicks: 1,
        })
        .ok()
    });
    assert!(clicked.is_some());

    let cyrillic: String = (0x0410u32..0x0454u32).filter_map(char::from_u32).collect();
    let expected = format!("FirstKey_123 {cyrillic} → ✓");
    let typed = session.engine.lock().ok().and_then(|eng| {
        eng.request(EngineCmd::Type {
            text: format!("{expected}\n"),
        })
        .ok()
    });
    assert!(typed.is_some());

    let mut got = String::new();
    for _ in 0..40 {
        if let Ok(s) = std::fs::read_to_string(&capture_file)
            && !s.is_empty()
        {
            got = s;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(got, expected);

    let clip_payload = "clip-exact-lI10O-✓";
    let set_ok = session.engine.lock().ok().and_then(|eng| {
        eng.request(EngineCmd::ClipboardSet {
            text: clip_payload.to_owned(),
            secret: false,
        })
        .ok()
    });
    assert!(set_ok.is_some());

    let read_back = session
        .engine
        .lock()
        .ok()
        .and_then(|eng| eng.request(EngineCmd::ClipboardGet).ok());
    assert!(matches!(
        read_back,
        Some(EngineReply::Clipboard(ref s)) if s == clip_payload
    ));

    let mut paste_cmd = Command::new("wl-paste");
    paste_cmd
        .arg("--no-newline")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("XDG_RUNTIME_DIR", &session.runtime_dir)
        .env("WAYLAND_DISPLAY", &session.wayland_display);
    let external = Process::start(paste_cmd, Spawn::default())
        .and_then(|p| p.output(Some(Duration::from_secs(5))));
    assert!(external.as_ref().is_ok_and(|out| {
        out.status.success() && String::from_utf8_lossy(&out.stdout) == clip_payload
    }));

    let secret_set = session.engine.lock().ok().and_then(|eng| {
        eng.request(EngineCmd::ClipboardSet {
            text: "top-secret-canary".to_owned(),
            secret: true,
        })
        .ok()
    });
    assert!(secret_set.is_some());
    let secret_read = session
        .engine
        .lock()
        .ok()
        .map(|eng| eng.request(EngineCmd::ClipboardGet));
    assert!(matches!(secret_read, Some(Err(_))));

    session.close();
    assert!(!state_dir.exists());
}
