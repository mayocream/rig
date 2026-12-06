//! Isolated desktop session supervision, allowlist environment, disposable Firefox profiles,
//! and crash-proof teardown.
//!
//! All child processes start through `rig_tools::process::Process`, keeping process groups
//! in rig's ledger while releasing only the detached pipe-EOF teardown watchdog.

use std::collections::BTreeMap;
use std::path::Path;

/// Builds a strictly allowlisted environment for sway or a child GUI app.
/// Never inherits host Wayland, X11, D-Bus, or desktop session variables.
pub fn build_allowlist_env(
    state_dir: &Path,
    runtime_dir: &Path,
    swaysock: &Path,
    wayland_display: Option<&str>,
    dbus_addr: Option<&str>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_owned());
    let home = state_dir.join("home");
    env.insert("PATH".to_owned(), path);
    env.insert("LANG".to_owned(), "C.UTF-8".to_owned());
    env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    env.insert(
        "XDG_RUNTIME_DIR".to_owned(),
        runtime_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        home.join(".config").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_owned(),
        home.join(".cache").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".to_owned(),
        home.join(".local/share").to_string_lossy().into_owned(),
    );
    env.insert(
        "SWAYSOCK".to_owned(),
        swaysock.to_string_lossy().into_owned(),
    );
    if let Some(wd) = wayland_display {
        env.insert("WAYLAND_DISPLAY".to_owned(), wd.to_owned());
        env.insert("GDK_BACKEND".to_owned(), "wayland".to_owned());
        env.insert("QT_QPA_PLATFORM".to_owned(), "wayland".to_owned());
        env.insert("SDL_VIDEODRIVER".to_owned(), "wayland".to_owned());
        env.insert("MOZ_ENABLE_WAYLAND".to_owned(), "1".to_owned());
        env.insert(
            "ELECTRON_OZONE_PLATFORM_HINT".to_owned(),
            "wayland".to_owned(),
        );
    }
    if let Some(bus) = dbus_addr {
        env.insert("DBUS_SESSION_BUS_ADDRESS".to_owned(), bus.to_owned());
    }
    env
}

/// Returns `true` when `program` refers to Firefox so generic `launch` cannot touch a live profile.
pub fn is_firefox_program(program: &str) -> bool {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    matches!(
        base,
        "firefox" | "firefox-esr" | "firefox-bin" | "firefox-developer-edition"
    )
}

/// Returns the systemd unit glob covering every scope of one desktop session.
/// Uses a trailing hyphen so `rig-hd-P-1-*` never matches `rig-hd-P-10-*`.
pub fn scope_glob(unit_prefix: &str) -> String {
    format!("{unit_prefix}-*")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    use rig_harness::rig_tools::process::{Process, Spawn, kill_group_of};

    use super::{build_allowlist_env, is_firefox_program, scope_glob};
    use crate::error::DesktopError;
    use crate::sway_ipc;
    use crate::wl::{EngineHandle, PrivateSocket};

    const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
    const HELPER_TIMEOUT: Duration = Duration::from_secs(30);
    const STALE_UNOWNED_AGE: Duration = Duration::from_secs(60);
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    /// Disk-backed cache root for hidden-desktop sessions (never `/tmp`).
    pub fn cache_root() -> Result<PathBuf, DesktopError> {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg).join("rig-hidden-desktop"));
        }
        let home = std::env::var("HOME").map_err(|_| {
            DesktopError::Supervise("neither XDG_CACHE_HOME nor HOME is set".to_owned())
        })?;
        Ok(PathBuf::from(home)
            .join(".cache")
            .join("rig-hidden-desktop"))
    }

    fn run_helper(program: &str, args: &[&str]) -> bool {
        let mut cmd = Command::new(program);
        cmd.args(args);
        Process::start(cmd, Spawn::default())
            .and_then(|p| p.output(Some(HELPER_TIMEOUT)))
            .is_ok_and(|out| out.status.success())
    }

    fn stop_scopes(unit_prefix: &str) {
        let glob = scope_glob(unit_prefix);
        let _ = run_helper("systemctl", &["--user", "stop", &glob]);
    }

    /// Sweeps orphaned session directories whose owning `rig` PID is dead.
    pub fn sweep_stale_sessions() {
        let Ok(root) = cache_root() else {
            return;
        };
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let pid_file = dir.join("owner.pid");
            let is_dead = match fs::read_to_string(&pid_file) {
                Ok(text) => text
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .is_some_and(|pid| !pid_is_alive(pid)),
                Err(_) => fs::metadata(&dir)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age >= STALE_UNOWNED_AGE),
            };
            if is_dead {
                if let Ok(unit) = fs::read_to_string(dir.join("unit.name")) {
                    let unit = unit.trim();
                    if !unit.is_empty() {
                        stop_scopes(unit);
                    }
                }
                kill_recorded_pgids(&dir.join("pgids"));
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }

    fn pid_is_alive(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        // SAFETY: `kill(pid, 0)` only checks process existence.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    struct StartupGuard {
        swaysock: PathBuf,
        state_dir: PathBuf,
        unit_prefix: String,
        use_systemd: bool,
        children: Vec<Process>,
        watchdog: Option<(OwnedFd, Process)>,
        armed: bool,
    }

    impl Drop for StartupGuard {
        fn drop(&mut self) {
            if self.armed {
                cleanup_resources(
                    &self.swaysock,
                    &self.state_dir,
                    &self.unit_prefix,
                    self.use_systemd,
                    &mut self.children,
                    self.watchdog.take(),
                );
            }
        }
    }

    /// Live isolated Wayland desktop session. Dropping this tears down everything.
    pub struct DesktopSession {
        /// Unique session identifier.
        pub id: String,
        /// Private disk-backed state directory.
        pub state_dir: PathBuf,
        /// Private `XDG_RUNTIME_DIR` holding Wayland and sway IPC sockets.
        pub runtime_dir: PathBuf,
        /// Explicit path to sway's IPC Unix socket.
        pub swaysock: PathBuf,
        /// Compositor's Wayland socket name inside `runtime_dir`.
        pub wayland_display: String,
        /// Private D-Bus session address for this desktop.
        pub dbus_addr: String,
        /// Verified output width in pixels.
        pub width: u32,
        /// Verified output height in pixels.
        pub height: u32,
        unit_prefix: String,
        use_systemd: bool,
        /// Persistent Wayland engine handle.
        pub engine: Mutex<EngineHandle>,
        children: Mutex<Vec<Process>>,
        app_counter: AtomicU64,
        watchdog: Mutex<Option<(OwnedFd, Process)>>,
        closed: AtomicBool,
    }

    impl DesktopSession {
        /// Starts a fresh isolated headless sway desktop and connects the persistent Wayland engine.
        pub fn start(size: [u32; 2]) -> Result<Self, DesktopError> {
            sweep_stale_sessions();

            let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let id = format!("{pid}-{seq}");
            let unit_prefix = format!("rig-hd-{id}");

            let root = cache_root()?;
            fs::create_dir_all(&root).map_err(|e| {
                DesktopError::Supervise(format!("cannot create `{}`: {e}", root.display()))
            })?;
            let state_dir = root.join(&id);
            fs::create_dir_all(&state_dir).map_err(|e| {
                DesktopError::Supervise(format!("cannot create `{}`: {e}", state_dir.display()))
            })?;
            fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                DesktopError::Supervise(format!("chmod 0700 `{}` failed: {e}", state_dir.display()))
            })?;

            let runtime_dir = state_dir.join("rt");
            let home_dir = state_dir.join("home");
            let swaysock = runtime_dir.join("sway.sock");
            let use_systemd = systemd_user_available();

            let mut guard = StartupGuard {
                swaysock: swaysock.clone(),
                state_dir: state_dir.clone(),
                unit_prefix: unit_prefix.clone(),
                use_systemd,
                children: Vec::new(),
                watchdog: None,
                armed: true,
            };

            fs::write(state_dir.join("owner.pid"), format!("{pid}\n"))
                .map_err(|e| DesktopError::Supervise(format!("cannot write owner.pid: {e}")))?;
            fs::write(state_dir.join("unit.name"), format!("{unit_prefix}\n"))
                .map_err(|e| DesktopError::Supervise(format!("cannot write unit.name: {e}")))?;

            for dir in [&runtime_dir, &home_dir] {
                fs::create_dir_all(dir).map_err(|e| {
                    DesktopError::Supervise(format!("cannot create `{}`: {e}", dir.display()))
                })?;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                    DesktopError::Supervise(format!("chmod 0700 `{}` failed: {e}", dir.display()))
                })?;
            }

            let env_file = runtime_dir.join("session.env");
            let env_tmp = runtime_dir.join("session.env.tmp");
            let cfg_file = state_dir.join("sway.cfg");
            let sway_log = state_dir.join("sway.log");

            let [width, height] = size;
            let cfg = format!(
                "output HEADLESS-1 mode {width}x{height} scale 1\n\
                 xwayland disable\n\
                 default_border none\n\
                 focus_follows_mouse no\n\
                 mouse_warping none\n\
                 workspace_layout tabbed\n\
                 exec sh -c 'printf \"WAYLAND_DISPLAY=%s\\nDBUS_SESSION_BUS_ADDRESS=%s\\n\" \"$WAYLAND_DISPLAY\" \"$DBUS_SESSION_BUS_ADDRESS\" > \"$HD_ENV_TMP\" && mv \"$HD_ENV_TMP\" \"$HD_ENV_FILE\"'\n"
            );
            fs::write(&cfg_file, cfg)
                .map_err(|e| DesktopError::Supervise(format!("cannot write sway config: {e}")))?;

            guard.watchdog = Some(spawn_watchdog(
                &state_dir,
                &swaysock,
                &unit_prefix,
                use_systemd,
            )?);

            let mut env = build_allowlist_env(&state_dir, &runtime_dir, &swaysock, None, None);
            env.insert("WLR_BACKENDS".to_owned(), "headless".to_owned());
            env.insert("WLR_LIBINPUT_NO_DEVICES".to_owned(), "1".to_owned());
            env.insert("WLR_RENDERER".to_owned(), "pixman".to_owned());
            env.insert(
                "HD_ENV_TMP".to_owned(),
                env_tmp.to_string_lossy().into_owned(),
            );
            env.insert(
                "HD_ENV_FILE".to_owned(),
                env_file.to_string_lossy().into_owned(),
            );

            let log_file = File::create(&sway_log).map_err(|e| {
                DesktopError::Supervise(format!("cannot create `{}`: {e}", sway_log.display()))
            })?;
            let log_err = log_file
                .try_clone()
                .map_err(|e| DesktopError::Supervise(format!("cannot clone sway log fd: {e}")))?;

            let sway_proc = spawn_isolated(
                use_systemd,
                &format!("{unit_prefix}-compositor"),
                &env,
                "dbus-run-session",
                &[
                    "--".to_owned(),
                    "sway".to_owned(),
                    "-c".to_owned(),
                    cfg_file.to_string_lossy().into_owned(),
                ],
                Stdio::from(log_file),
                Stdio::from(log_err),
            )?;
            record_pgid(&state_dir.join("pgids"), sway_proc.id());
            guard.children.push(sway_proc);

            let (wayland_display, dbus_addr) = {
                let sway_ref = guard.children.first_mut().ok_or_else(|| {
                    DesktopError::Supervise("missing compositor child".to_owned())
                })?;
                wait_for_readiness(sway_ref, &runtime_dir, &swaysock, &env_file, &sway_log)?
            };

            let wl_socket = PrivateSocket(runtime_dir.join(&wayland_display));
            let engine = EngineHandle::connect(wl_socket, [width, height])?;
            let actual_w = engine.width;
            let actual_h = engine.height;
            if actual_w != width || actual_h != height {
                drop(engine);
                return Err(DesktopError::Supervise(format!(
                    "compositor output size {actual_w}x{actual_h} did not match requested {width}x{height}"
                )));
            }

            guard.armed = false;
            let children = std::mem::take(&mut guard.children);
            let watchdog = guard.watchdog.take();

            Ok(Self {
                id,
                state_dir,
                runtime_dir,
                swaysock,
                wayland_display,
                dbus_addr,
                width: actual_w,
                height: actual_h,
                unit_prefix,
                use_systemd,
                engine: Mutex::new(engine),
                children: Mutex::new(children),
                app_counter: AtomicU64::new(1),
                watchdog: Mutex::new(watchdog),
                closed: AtomicBool::new(false),
            })
        }

        /// Launches a program by exact argv array inside the isolated desktop.
        pub fn launch_argv(&self, argv: &[String]) -> Result<String, DesktopError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(DesktopError::Supervise(
                    "hidden desktop is closed".to_owned(),
                ));
            }
            let Some((program, args)) = argv.split_first() else {
                return Err(DesktopError::InvalidArgs("empty argv".to_owned()));
            };
            if is_firefox_program(program) {
                return Err(DesktopError::InvalidArgs(
                    "use `desktop` action `browser` for Firefox so it always runs on an isolated disposable profile"
                        .to_owned(),
                ));
            }
            self.spawn_app(program, args)
        }

        /// Launches Firefox on a fresh disposable profile or a disposable copy of `copy_profile`.
        pub fn launch_browser(
            &self,
            url: &str,
            copy_profile: Option<&Path>,
        ) -> Result<String, DesktopError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(DesktopError::Supervise(
                    "hidden desktop is closed".to_owned(),
                ));
            }
            let idx = self.app_counter.fetch_add(1, Ordering::Relaxed);
            let profile_dir = self.state_dir.join(format!("ff-profile-{idx}"));
            if let Some(src) = copy_profile {
                prepare_copied_firefox_profile(src, &profile_dir)?;
            } else {
                fs::create_dir_all(&profile_dir).map_err(|e| {
                    DesktopError::Supervise(format!("cannot create Firefox profile dir: {e}"))
                })?;
                fs::set_permissions(&profile_dir, fs::Permissions::from_mode(0o700)).map_err(
                    |e| DesktopError::Supervise(format!("chmod Firefox profile dir failed: {e}")),
                )?;
                write_disposable_firefox_prefs(&profile_dir)?;
            }
            let args = vec![
                "--no-remote".to_owned(),
                "--profile".to_owned(),
                profile_dir.to_string_lossy().into_owned(),
                "--width".to_owned(),
                self.width.to_string(),
                "--height".to_owned(),
                self.height.to_string(),
                url.to_owned(),
            ];
            self.spawn_app("firefox", &args)
        }

        fn spawn_app(&self, program: &str, args: &[String]) -> Result<String, DesktopError> {
            let before_ids: Vec<i64> = sway_ipc::get_windows(&self.swaysock)
                .unwrap_or_default()
                .into_iter()
                .map(|w| w.id)
                .collect();

            let n = self.app_counter.fetch_add(1, Ordering::Relaxed);
            let log_path = self.state_dir.join(format!("app-{n}.log"));
            let log_file = File::create(&log_path)
                .map_err(|e| DesktopError::Supervise(format!("cannot create app log: {e}")))?;
            let log_err = log_file
                .try_clone()
                .map_err(|e| DesktopError::Supervise(format!("cannot clone app log: {e}")))?;

            let env = build_allowlist_env(
                &self.state_dir,
                &self.runtime_dir,
                &self.swaysock,
                Some(&self.wayland_display),
                Some(&self.dbus_addr),
            );

            let child_pid = {
                let mut list = self
                    .children
                    .lock()
                    .map_err(|_| DesktopError::LockPoisoned("desktop child"))?;
                if self.closed.load(Ordering::Acquire) {
                    return Err(DesktopError::Supervise(
                        "hidden desktop was closed before launch".to_owned(),
                    ));
                }
                let proc = spawn_isolated(
                    self.use_systemd,
                    &format!("{}-app-{n}", self.unit_prefix),
                    &env,
                    program,
                    args,
                    Stdio::from(log_file),
                    Stdio::from(log_err),
                )?;
                let pid = proc.id();
                record_pgid(&self.state_dir.join("pgids"), pid);
                list.push(proc);
                pid
            };

            let deadline = Instant::now() + Duration::from_secs(8);
            let mut appeared = false;
            while Instant::now() < deadline {
                if self.closed.load(Ordering::Acquire) {
                    return Err(DesktopError::Supervise(
                        "hidden desktop was closed during launch".to_owned(),
                    ));
                }
                if let Ok(mut list) = self.children.lock()
                    && let Some(pos) = list.iter().position(|c| c.id() == child_pid)
                    && let Some(proc_ref) = list.get_mut(pos)
                    && let Ok(Some(status)) = proc_ref.try_wait()
                {
                    let _ = list.remove(pos);
                    if !status.success() {
                        let tail = read_log_tail(&log_path, 800);
                        return Err(DesktopError::Supervise(format!(
                            "`{program}` exited early ({status}). Log:\n{tail}"
                        )));
                    }
                    break;
                }
                if let Ok(windows) = sway_ipc::get_windows(&self.swaysock)
                    && windows.iter().any(|w| !before_ids.contains(&w.id))
                {
                    appeared = true;
                    std::thread::sleep(Duration::from_millis(250));
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }

            if appeared {
                Ok(format!("launched `{program}` (window appeared)"))
            } else {
                Ok(format!(
                    "launched `{program}` (no new window detected within 8s; check screenshot or log `{}`)",
                    log_path.display()
                ))
            }
        }

        /// Idempotent teardown: stops compositor, scopes, and child groups first so any
        /// blocked Wayland socket wait unblocks immediately, then deletes state and stops the engine.
        pub fn close(&self) {
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            let mut kids = self
                .children
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let watchdog = self.watchdog.lock().ok().and_then(|mut g| g.take());
            cleanup_resources(
                &self.swaysock,
                &self.state_dir,
                &self.unit_prefix,
                self.use_systemd,
                &mut kids,
                watchdog,
            );
            if let Ok(mut engine) = self.engine.lock() {
                engine.shutdown();
            }
        }
    }

    impl Drop for DesktopSession {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// Prepares a disposable reflink copy of a Firefox profile directory, resolving any symlink
    /// on the source root and removing all symlinks inside the copy before writing prefs.
    pub fn prepare_copied_firefox_profile(src: &Path, dst: &Path) -> Result<(), DesktopError> {
        let real_src = fs::canonicalize(src).map_err(|e| {
            DesktopError::InvalidArgs(format!(
                "cannot resolve `copy_profile` `{}`: {e}",
                src.display()
            ))
        })?;
        if !real_src.is_dir() {
            return Err(DesktopError::InvalidArgs(format!(
                "`copy_profile` `{}` is not an existing directory",
                src.display()
            )));
        }
        let mut cmd = Command::new("cp");
        cmd.args(["-a", "--reflink=auto"]).arg(&real_src).arg(dst);
        let out = Process::start(cmd, Spawn::default())
            .and_then(|p| p.output(Some(Duration::from_secs(60))))
            .map_err(|e| DesktopError::Supervise(format!("failed to copy Firefox profile: {e}")))?;
        if !out.status.success() {
            return Err(DesktopError::Supervise(format!(
                "`cp -a --reflink=auto` failed with {}",
                out.status
            )));
        }
        let dst_meta = fs::symlink_metadata(dst).map_err(|e| {
            DesktopError::Supervise(format!(
                "cannot stat copied profile `{}`: {e}",
                dst.display()
            ))
        })?;
        if !dst_meta.is_dir() || dst_meta.file_type().is_symlink() {
            let _ = fs::remove_file(dst);
            return Err(DesktopError::Supervise(
                "copied Firefox profile destination is not a real directory".to_owned(),
            ));
        }
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o700));

        for fixed in ["lock", ".parentlock", "cache2"] {
            let p = dst.join(fixed);
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.file_type().is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        if let Ok(entries) = fs::read_dir(dst) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("sessionstore") {
                    let p = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&p) {
                        if meta.file_type().is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
        strip_all_symlinks(dst)?;
        write_disposable_firefox_prefs(dst)
    }

    fn strip_all_symlinks(root: &Path) -> Result<(), DesktopError> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    fs::remove_file(&path).map_err(|e| {
                        DesktopError::Supervise(format!(
                            "failed to remove symlink `{}` inside copied profile: {e}",
                            path.display()
                        ))
                    })?;
                } else if meta.file_type().is_dir() {
                    stack.push(path);
                }
            }
        }
        Ok(())
    }

    fn write_disposable_firefox_prefs(profile_dir: &Path) -> Result<(), DesktopError> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(profile_dir.join("user.js"))
            .map_err(|e| {
                DesktopError::Supervise(format!("cannot write disposable Firefox user.js: {e}"))
            })?;
        writeln!(
            file,
            "\n// Added by rig-hidden-desktop-wayland (disposable profile)\n\
             user_pref(\"identity.fxaccounts.enabled\", false);\n\
             user_pref(\"services.sync.enabled\", false);\n\
             user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
             user_pref(\"browser.sessionstore.resume_from_crash\", false);\n"
        )
        .map_err(|e| DesktopError::Supervise(format!("cannot write user.js prefs: {e}")))
    }

    fn systemd_user_available() -> bool {
        run_helper(
            "systemd-run",
            &["--user", "--scope", "--quiet", "--", "true"],
        )
    }

    fn spawn_isolated(
        use_systemd: bool,
        unit: &str,
        env: &BTreeMap<String, String>,
        program: &str,
        args: &[String],
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<Process, DesktopError> {
        let mut cmd = if use_systemd {
            let mut c = Command::new("systemd-run");
            c.args([
                "--user",
                "--scope",
                "--quiet",
                &format!("--unit={unit}"),
                "--",
            ]);
            c.arg("env").arg("-i");
            for (k, v) in env {
                c.arg(format!("{k}={v}"));
            }
            c.arg(program);
            c.args(args);
            c
        } else {
            let mut c = Command::new(program);
            c.env_clear();
            c.envs(env);
            c.args(args);
            c
        };
        cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
        Process::start_with_stdio(cmd)
            .map_err(|e| DesktopError::Supervise(format!("failed to spawn `{program}`: {e}")))
    }

    fn record_pgid(pgids_file: &Path, pid: u32) {
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(pgids_file)
        {
            let _ = writeln!(f, "{pid}");
        }
    }

    fn kill_recorded_pgids(pgids_file: &Path) {
        let Ok(text) = fs::read_to_string(pgids_file) else {
            return;
        };
        for pid in text
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .filter(|&p| p > 0)
        {
            kill_group_of(pid);
        }
    }

    fn spawn_watchdog(
        state_dir: &Path,
        swaysock: &Path,
        unit_prefix: &str,
        use_systemd: bool,
    ) -> Result<(OwnedFd, Process), DesktopError> {
        let mut fds = [-1i32; 2];
        // SAFETY: valid 2-element int array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(DesktopError::Supervise(format!(
                "watchdog pipe2 failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fds created by `pipe2`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let glob = scope_glob(unit_prefix);
        let script = if use_systemd {
            r#"cat >/dev/null 2>&1; SWAYSOCK="$1" swaymsg exit >/dev/null 2>&1 || true; systemctl --user stop "$2" >/dev/null 2>&1 || true; rm -rf -- "$3""#
        } else {
            r#"cat >/dev/null 2>&1; SWAYSOCK="$1" swaymsg exit >/dev/null 2>&1 || true; if [ -f "$3/pgids" ]; then while read -r p; do [ -n "$p" ] && kill -TERM "-$p" 2>/dev/null || true; done < "$3/pgids"; sleep 0.2; while read -r p; do [ -n "$p" ] && kill -KILL "-$p" 2>/dev/null || true; done < "$3/pgids"; fi; rm -rf -- "$3""#
        };

        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "hd-watchdog"])
            .arg(swaysock)
            .arg(&glob)
            .arg(state_dir)
            .stdin(Stdio::from(read_fd))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Process::start_with_stdio already detaches into its own session (setsid);
        // release() takes it off rig's ledger so it survives exit long enough to clean up.
        let mut proc = Process::start_with_stdio(cmd).map_err(|e| {
            DesktopError::Supervise(format!("failed to spawn teardown watchdog: {e}"))
        })?;
        proc.release();
        Ok((write_fd, proc))
    }

    fn wait_for_readiness(
        sway_proc: &mut Process,
        runtime_dir: &Path,
        swaysock: &Path,
        env_file: &Path,
        sway_log: &Path,
    ) -> Result<(String, String), DesktopError> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = sway_proc.try_wait() {
                let tail = read_log_tail(sway_log, 1200);
                return Err(DesktopError::Supervise(format!(
                    "headless sway exited early ({status}). Log:\n{tail}"
                )));
            }
            if let Ok(text) = fs::read_to_string(env_file) {
                let mut wd = None;
                let mut dbus = None;
                for line in text.lines() {
                    if let Some(v) = line.strip_prefix("WAYLAND_DISPLAY=")
                        && !v.is_empty()
                    {
                        wd = Some(v.trim().to_owned());
                    } else if let Some(v) = line.strip_prefix("DBUS_SESSION_BUS_ADDRESS=")
                        && !v.is_empty()
                    {
                        dbus = Some(v.trim().to_owned());
                    }
                }
                if let (Some(wd), Some(dbus)) = (wd, dbus)
                    && runtime_dir.join(&wd).exists()
                    && swaysock.exists()
                    && sway_ipc::ping_version(swaysock).is_ok()
                {
                    return Ok((wd, dbus));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let tail = read_log_tail(sway_log, 1200);
        Err(DesktopError::Supervise(format!(
            "timed out waiting for headless sway to start. Log:\n{tail}"
        )))
    }

    fn cleanup_resources(
        swaysock: &Path,
        state_dir: &Path,
        unit_prefix: &str,
        use_systemd: bool,
        children: &mut Vec<Process>,
        watchdog: Option<(OwnedFd, Process)>,
    ) {
        if swaysock.exists() {
            let _ = sway_ipc::run_command(swaysock, "exit");
        }
        if use_systemd {
            stop_scopes(unit_prefix);
        }
        for mut child in children.drain(..) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                continue;
            }
            let _ = child.stop(Duration::from_millis(200));
        }
        let _ = fs::remove_dir_all(state_dir);
        if let Some((fd, mut wd_proc)) = watchdog {
            let _ = fd.as_raw_fd();
            drop(fd);
            let _ = wd_proc.wait_for(Duration::from_secs(5));
        }
    }

    fn read_log_tail(path: &Path, max_bytes: usize) -> String {
        let Ok(bytes) = fs::read(path) else {
            return "(no log)".to_owned();
        };
        let start = bytes.len().saturating_sub(max_bytes);
        String::from_utf8_lossy(bytes.get(start..).unwrap_or_default()).into_owned()
    }
}

#[cfg(not(target_os = "linux"))]
mod unsupported {
    use std::path::PathBuf;

    use crate::error::DesktopError;

    /// Placeholder session type on non-Linux targets; starting a desktop returns `UnsupportedPlatform`.
    pub struct DesktopSession {
        /// Unused on non-Linux targets.
        pub state_dir: PathBuf,
        /// Unused on non-Linux targets.
        pub wayland_display: String,
        /// Unused on non-Linux targets.
        pub width: u32,
        /// Unused on non-Linux targets.
        pub height: u32,
    }

    impl DesktopSession {
        /// Always returns `DesktopError::UnsupportedPlatform` off Linux.
        pub fn start(_size: [u32; 2]) -> Result<Self, DesktopError> {
            Err(DesktopError::UnsupportedPlatform)
        }

        /// No-op on non-Linux targets.
        pub fn close(&self) {}
    }
}

#[cfg(target_os = "linux")]
pub use linux::{DesktopSession, cache_root, prepare_copied_firefox_profile, sweep_stale_sessions};
#[cfg(not(target_os = "linux"))]
pub use unsupported::DesktopSession;
