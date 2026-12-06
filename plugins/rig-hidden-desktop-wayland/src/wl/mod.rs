//! Persistent in-process Wayland engine and XKB keymap synthesizer.
//!
//! On Linux, connects only to an explicit private Wayland Unix socket path,
//! verifies a `HEADLESS-*` output, owns a persistent virtual keyboard and
//! virtual pointer, captures screenshots in memory via `zwlr_screencopy_manager_v1`,
//! and serves the isolated clipboard via `zwlr_data_control_manager_v1`.

pub mod keymap;
#[cfg(target_os = "linux")]
pub mod vkbd_proto;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use wayland_client::backend::WaylandError;
    use wayland_client::protocol::{
        wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    };
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
        zwlr_data_control_source_v1,
    };
    use wayland_protocols_wlr::screencopy::v1::client::{
        zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
    };
    use wayland_protocols_wlr::virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
    };

    use super::keymap::{KeyStroke, KeymapState, parse_chord};
    use super::vkbd_proto::client::{zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1};
    use crate::error::DesktopError;
    use crate::schema::{MAX_CLIPBOARD_BYTES, MAX_TYPE_CHARS, MouseButton, ScrollDir};

    const BASE_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
    const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(3);
    const SCREENCOPY_TIMEOUT: Duration = Duration::from_secs(5);
    const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
    const MIME_UTF8: &str = "text/plain;charset=utf-8";
    const MIME_UTF8_STRING: &str = "UTF8_STRING";
    const MIME_PLAIN: &str = "text/plain";

    /// Explicit private Wayland socket path; prevents accidental connection to the host desktop.
    #[derive(Debug, Clone)]
    pub struct PrivateSocket(pub PathBuf);

    /// Encoded PNG screenshot returned from the Wayland engine.
    #[derive(Debug, Clone)]
    pub struct Screenshot {
        /// Captured width in pixels.
        pub width: u32,
        /// Captured height in pixels.
        pub height: u32,
        /// PNG-encoded RGB bytes.
        pub png_bytes: Vec<u8>,
    }

    /// Commands executed serially on the Wayland engine thread.
    pub enum EngineCmd {
        /// Capture full output or `[x, y, width, height]` region.
        Screenshot {
            /// Optional crop region in screenshot pixels.
            region: Option<[u32; 4]>,
        },
        /// Move pointer and click `button` `clicks` times.
        Click {
            /// X pixel coordinate.
            x: u32,
            /// Y pixel coordinate.
            y: u32,
            /// Mouse button.
            button: MouseButton,
            /// Click repeat count.
            clicks: u8,
        },
        /// Move pointer without clicking.
        Move {
            /// X pixel coordinate.
            x: u32,
            /// Y pixel coordinate.
            y: u32,
        },
        /// Press `button`, interpolate pointer motion from `from` to `to`, and release.
        Drag {
            /// Start `[x, y]`.
            from: [u32; 2],
            /// End `[x, y]`.
            to: [u32; 2],
            /// Mouse button to hold.
            button: MouseButton,
        },
        /// Move pointer and emit discrete scroll wheel steps.
        Scroll {
            /// X pixel coordinate.
            x: u32,
            /// Y pixel coordinate.
            y: u32,
            /// Scroll direction.
            direction: ScrollDir,
            /// Wheel step count.
            amount: u32,
        },
        /// Press a key or modifier chord.
        Key {
            /// Key chord string.
            chord: String,
        },
        /// Type UTF-8 text via the persistent virtual keyboard.
        Type {
            /// Text to type.
            text: String,
        },
        /// Read exact UTF-8 text from the isolated clipboard.
        ClipboardGet,
        /// Set the isolated clipboard selection.
        ClipboardSet {
            /// UTF-8 payload.
            text: String,
            /// When `true`, `ClipboardGet` refuses to echo the selection back.
            secret: bool,
        },
        /// Stop the Wayland engine thread.
        Shutdown,
    }

    /// Reply returned by the engine thread.
    pub enum EngineReply {
        /// Short acknowledgement message.
        Ack(String),
        /// Captured PNG screenshot.
        Screenshot(Screenshot),
        /// Exact UTF-8 clipboard text.
        Clipboard(String),
    }

    struct Envelope {
        cmd: EngineCmd,
        deadline: Instant,
        reply: Sender<Result<EngineReply, DesktopError>>,
    }

    /// Handle to the running Wayland engine thread.
    pub struct EngineHandle {
        tx: Sender<Envelope>,
        wake_tx: OwnedFd,
        done_rx: Receiver<()>,
        join: Option<JoinHandle<()>>,
        /// Verified output width in pixels.
        pub width: u32,
        /// Verified output height in pixels.
        pub height: u32,
    }

    impl EngineHandle {
        /// Connects to `socket`, verifies `HEADLESS-*` at `expected_size`, creates persistent
        /// virtual input and clipboard devices, and spawns the background event thread.
        pub fn connect(
            socket: PrivateSocket,
            expected_size: [u32; 2],
        ) -> Result<Self, DesktopError> {
            let (tx, rx) = mpsc::channel::<Envelope>();
            let (wake_rx, wake_tx) = make_pipe()?;
            set_nonblocking(&wake_rx)?;
            set_nonblocking(&wake_tx)?;

            let (ready_tx, ready_rx) = mpsc::channel::<Result<[u32; 2], DesktopError>>();
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let join = thread::Builder::new()
                .name("hd-wayland".to_owned())
                .spawn(move || {
                    engine_main(socket, expected_size, rx, wake_rx, ready_tx);
                    let _ = done_tx.send(());
                })
                .map_err(|e| {
                    DesktopError::Wayland(format!("failed to spawn Wayland engine thread: {e}"))
                })?;

            match ready_rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok([width, height])) => Ok(Self {
                    tx,
                    wake_tx,
                    done_rx,
                    join: Some(join),
                    width,
                    height,
                }),
                Ok(Err(e)) => {
                    let _ = done_rx.recv_timeout(SHUTDOWN_JOIN_TIMEOUT);
                    Err(e)
                }
                Err(_) => Err(DesktopError::Wayland(
                    "timed out waiting for Wayland engine readiness".to_owned(),
                )),
            }
        }

        /// Sends a command to the engine thread and waits for its result within a bounded deadline.
        pub fn request(&self, cmd: EngineCmd) -> Result<EngineReply, DesktopError> {
            let timeout = match &cmd {
                EngineCmd::Type { text } => {
                    let extra_ms = u64::try_from(text.chars().count())
                        .unwrap_or(0)
                        .saturating_mul(15);
                    BASE_COMMAND_TIMEOUT.saturating_add(Duration::from_millis(extra_ms))
                }
                _ => BASE_COMMAND_TIMEOUT,
            };
            let deadline = Instant::now() + timeout;
            let (reply_tx, reply_rx) = mpsc::channel();
            self.tx
                .send(Envelope {
                    cmd,
                    deadline,
                    reply: reply_tx,
                })
                .map_err(|_| {
                    DesktopError::Wayland("Wayland engine thread is no longer running".to_owned())
                })?;
            signal_pipe(&self.wake_tx);
            reply_rx
                .recv_timeout(timeout.saturating_add(Duration::from_secs(1)))
                .map_err(|_| DesktopError::Wayland("Wayland engine command timed out".to_owned()))?
        }

        /// Shuts down the engine thread with a bounded wait so close cannot hang indefinitely.
        pub fn shutdown(&mut self) {
            let (reply_tx, reply_rx) = mpsc::channel();
            if self
                .tx
                .send(Envelope {
                    cmd: EngineCmd::Shutdown,
                    deadline: Instant::now() + SHUTDOWN_JOIN_TIMEOUT,
                    reply: reply_tx,
                })
                .is_ok()
            {
                signal_pipe(&self.wake_tx);
                let _ = reply_rx.recv_timeout(SHUTDOWN_JOIN_TIMEOUT);
            }
            if self.done_rx.recv_timeout(SHUTDOWN_JOIN_TIMEOUT).is_ok()
                && let Some(join) = self.join.take()
            {
                let _ = join.join();
            } else {
                self.join = None;
            }
        }
    }

    impl Drop for EngineHandle {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    #[derive(Default)]
    struct Globals {
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        output: Option<wl_output::WlOutput>,
        output_name: Option<String>,
        output_size: Option<[u32; 2]>,
        vkbd_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
        vptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
        screencopy_mgr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
        data_ctrl_mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    }

    #[derive(Default)]
    struct FrameCapture {
        format: Option<wl_shm::Format>,
        width: u32,
        height: u32,
        stride: u32,
        y_invert: bool,
        buffer_done: bool,
        ready: bool,
        failed: bool,
    }

    #[derive(Default)]
    struct WlState {
        globals: Globals,
        capture: Option<FrameCapture>,
        offers: HashMap<u32, Vec<String>>,
        current_offer: Option<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1>,
        own_source: Option<zwlr_data_control_source_v1::ZwlrDataControlSourceV1>,
        own_clipboard: Option<Arc<[u8]>>,
        own_clipboard_is_secret: bool,
    }

    delegate_noop!(WlState: ignore wl_shm::WlShm);
    delegate_noop!(WlState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(WlState: ignore wl_buffer::WlBuffer);
    delegate_noop!(WlState: ignore wl_seat::WlSeat);
    delegate_noop!(WlState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
    delegate_noop!(WlState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
    delegate_noop!(WlState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
    delegate_noop!(WlState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
    delegate_noop!(WlState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
    delegate_noop!(WlState: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);

    impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            (): &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_shm" if state.globals.shm.is_none() => {
                        state.globals.shm = Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    "wl_seat" if state.globals.seat.is_none() => {
                        state.globals.seat = Some(registry.bind(name, version.min(7), qh, ()));
                    }
                    "wl_output" if state.globals.output.is_none() => {
                        state.globals.output = Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    "zwp_virtual_keyboard_manager_v1" if state.globals.vkbd_mgr.is_none() => {
                        state.globals.vkbd_mgr = Some(registry.bind(name, 1, qh, ()));
                    }
                    "zwlr_virtual_pointer_manager_v1" if state.globals.vptr_mgr.is_none() => {
                        state.globals.vptr_mgr = Some(registry.bind(name, version.min(2), qh, ()));
                    }
                    "zwlr_screencopy_manager_v1" if state.globals.screencopy_mgr.is_none() => {
                        state.globals.screencopy_mgr =
                            Some(registry.bind(name, version.min(3), qh, ()));
                    }
                    "zwlr_data_control_manager_v1" if state.globals.data_ctrl_mgr.is_none() => {
                        state.globals.data_ctrl_mgr =
                            Some(registry.bind(name, version.min(2), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_output::Event::Name { name } => {
                    state.globals.output_name = Some(name);
                }
                wl_output::Event::Mode {
                    flags: WEnum::Value(flags),
                    width,
                    height,
                    ..
                } if flags.contains(wl_output::Mode::Current) => {
                    if let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) {
                        state.globals.output_size = Some([w, h]);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
            event: zwlr_screencopy_frame_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let Some(cap) = state.capture.as_mut() else {
                return;
            };
            match event {
                zwlr_screencopy_frame_v1::Event::Buffer {
                    format,
                    width,
                    height,
                    stride,
                } => {
                    if let WEnum::Value(fmt) = format {
                        cap.format = Some(fmt);
                    }
                    cap.width = width;
                    cap.height = height;
                    cap.stride = stride;
                }
                zwlr_screencopy_frame_v1::Event::BufferDone => {
                    cap.buffer_done = true;
                }
                zwlr_screencopy_frame_v1::Event::Flags {
                    flags: WEnum::Value(f),
                } => {
                    cap.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                }
                zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                    cap.ready = true;
                }
                zwlr_screencopy_frame_v1::Event::Failed => {
                    cap.failed = true;
                }
                _ => {}
            }
        }
    }

    impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
            event: zwlr_data_control_device_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_data_control_device_v1::Event::DataOffer { id } => {
                    state.offers.insert(id.id().protocol_id(), Vec::new());
                }
                zwlr_data_control_device_v1::Event::Selection { id } => {
                    if let Some(old) = state.current_offer.take() {
                        state.offers.remove(&old.id().protocol_id());
                        old.destroy();
                    }
                    state.current_offer = id;
                }
                zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                    state.offers.remove(&offer.id().protocol_id());
                    offer.destroy();
                }
                zwlr_data_control_device_v1::Event::Finished => {
                    if let Some(old) = state.current_offer.take() {
                        old.destroy();
                    }
                    state.offers.clear();
                }
                _ => {}
            }
        }

        wayland_client::event_created_child!(WlState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for WlState {
        fn event(
            state: &mut Self,
            offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
            event: zwlr_data_control_offer_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
                state
                    .offers
                    .entry(offer.id().protocol_id())
                    .or_default()
                    .push(mime_type);
            }
        }
    }

    impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            source: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
            event: zwlr_data_control_source_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_data_control_source_v1::Event::Send { fd, .. } => {
                    if let Some(bytes) = state.own_clipboard.clone() {
                        let _ = thread::Builder::new()
                            .name("hd-clip-send".to_owned())
                            .spawn(move || {
                                let mut file = File::from(fd);
                                let _ = file.write_all(&bytes);
                            });
                    }
                }
                zwlr_data_control_source_v1::Event::Cancelled => {
                    let is_ours = state
                        .own_source
                        .as_ref()
                        .is_some_and(|s| s.id() == source.id());
                    if is_ours {
                        state.own_source = None;
                        state.own_clipboard = None;
                        state.own_clipboard_is_secret = false;
                    }
                    source.destroy();
                }
                _ => {}
            }
        }
    }

    struct Devices {
        shm: wl_shm::WlShm,
        output: wl_output::WlOutput,
        vkbd: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        vptr: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        screencopy_mgr: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        data_ctrl_mgr: zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        data_device: zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        keymap: KeymapState,
        started: Instant,
        width: u32,
        height: u32,
    }

    impl Devices {
        fn now_ms(&self) -> u32 {
            (self.started.elapsed().as_millis() & 0xFFFF_FFFF) as u32
        }

        fn upload_keymap(
            &mut self,
            conn: &Connection,
            queue: &mut EventQueue<WlState>,
            state: &mut WlState,
            deadline: Instant,
        ) -> Result<(), DesktopError> {
            let text = self.keymap.render_xkb_keymap();
            let bytes = text.as_bytes();
            let fd = create_memfd("hd-keymap", bytes)?;
            let size = u32::try_from(bytes.len())
                .map_err(|_| DesktopError::Wayland("keymap too large".to_owned()))?;
            self.vkbd
                .keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), size);
            bounded_roundtrip(conn, queue, state, deadline, "keymap upload")?;
            thread::sleep(Duration::from_millis(25));
            self.keymap.mark_uploaded();
            Ok(())
        }

        fn send_stroke(&self, conn: &Connection, stroke: KeyStroke) -> Result<(), DesktopError> {
            let t = self.now_ms();
            if stroke.mods != 0 {
                self.vkbd.modifiers(stroke.mods, 0, 0, 0);
            }
            self.vkbd
                .key(t, stroke.evdev, wl_keyboard::KeyState::Pressed as u32);
            self.vkbd.key(
                t.wrapping_add(1),
                stroke.evdev,
                wl_keyboard::KeyState::Released as u32,
            );
            if stroke.mods != 0 {
                self.vkbd.modifiers(0, 0, 0, 0);
            }
            conn.flush()
                .map_err(|e| DesktopError::Wayland(format!("Wayland flush after key failed: {e}")))
        }

        fn check_coords(&self, x: u32, y: u32) -> Result<(), DesktopError> {
            if x >= self.width || y >= self.height {
                return Err(DesktopError::InvalidArgs(format!(
                    "coordinates [{x}, {y}] out of bounds for {}x{} screen",
                    self.width, self.height
                )));
            }
            Ok(())
        }

        fn move_pointer(&self, conn: &Connection, x: u32, y: u32) -> Result<(), DesktopError> {
            self.check_coords(x, y)?;
            let t = self.now_ms();
            self.vptr.motion_absolute(t, x, y, self.width, self.height);
            self.vptr.frame();
            conn.flush().map_err(|e| {
                DesktopError::Wayland(format!("Wayland flush after pointer move failed: {e}"))
            })
        }

        fn capture_png(
            &self,
            conn: &Connection,
            queue: &mut EventQueue<WlState>,
            qh: &QueueHandle<WlState>,
            state: &mut WlState,
            region: Option<[u32; 4]>,
        ) -> Result<Screenshot, DesktopError> {
            let frame = match region {
                None => self.screencopy_mgr.capture_output(1, &self.output, qh, ()),
                Some([x, y, w, h]) => {
                    if x.saturating_add(w) > self.width || y.saturating_add(h) > self.height {
                        return Err(DesktopError::InvalidArgs(format!(
                            "region [{x}, {y}, {w}, {h}] exceeds {}x{} screen",
                            self.width, self.height
                        )));
                    }
                    let xi = i32::try_from(x)
                        .map_err(|_| DesktopError::InvalidArgs("region x overflow".to_owned()))?;
                    let yi = i32::try_from(y)
                        .map_err(|_| DesktopError::InvalidArgs("region y overflow".to_owned()))?;
                    let wi = i32::try_from(w)
                        .map_err(|_| DesktopError::InvalidArgs("region w overflow".to_owned()))?;
                    let hi = i32::try_from(h)
                        .map_err(|_| DesktopError::InvalidArgs("region h overflow".to_owned()))?;
                    self.screencopy_mgr.capture_output_region(
                        1,
                        &self.output,
                        xi,
                        yi,
                        wi,
                        hi,
                        qh,
                        (),
                    )
                }
            };

            state.capture = Some(FrameCapture::default());
            let res = self.finish_capture(conn, &frame, queue, qh, state);
            frame.destroy();
            state.capture = None;
            res
        }

        fn finish_capture(
            &self,
            conn: &Connection,
            frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
            queue: &mut EventQueue<WlState>,
            qh: &QueueHandle<WlState>,
            state: &mut WlState,
        ) -> Result<Screenshot, DesktopError> {
            let deadline = Instant::now() + SCREENCOPY_TIMEOUT;
            conn.flush()
                .map_err(|e| DesktopError::Wayland(format!("screencopy flush failed: {e}")))?;

            loop {
                dispatch_until_event(conn, queue, state, deadline, "screencopy buffer info")?;
                let Some(cap) = state.capture.as_ref() else {
                    return Err(DesktopError::Wayland(
                        "internal capture state missing".to_owned(),
                    ));
                };
                if cap.failed {
                    return Err(DesktopError::Wayland(
                        "compositor failed screencopy frame".to_owned(),
                    ));
                }
                if cap.format.is_some() && (cap.buffer_done || frame.version() < 3) {
                    break;
                }
            }

            let (fmt, width, height, stride) = {
                let cap = state
                    .capture
                    .as_ref()
                    .ok_or_else(|| DesktopError::Wayland("capture state missing".to_owned()))?;
                let fmt = cap.format.ok_or_else(|| {
                    DesktopError::Wayland("screencopy frame reported no shm format".to_owned())
                })?;
                (fmt, cap.width, cap.height, cap.stride)
            };

            let buf_len = usize::try_from(stride)
                .ok()
                .and_then(|s| usize::try_from(height).ok().and_then(|h| s.checked_mul(h)))
                .ok_or_else(|| {
                    DesktopError::Wayland("screencopy buffer dimensions overflow".to_owned())
                })?;
            let pool_size = i32::try_from(buf_len)
                .map_err(|_| DesktopError::Wayland("screencopy buffer too large".to_owned()))?;
            let w_i32 = i32::try_from(width)
                .map_err(|_| DesktopError::Wayland("width overflow".to_owned()))?;
            let h_i32 = i32::try_from(height)
                .map_err(|_| DesktopError::Wayland("height overflow".to_owned()))?;
            let stride_i32 = i32::try_from(stride)
                .map_err(|_| DesktopError::Wayland("stride overflow".to_owned()))?;

            let memfd = create_sized_memfd("hd-screencopy", buf_len)?;
            let pool = self.shm.create_pool(memfd.as_fd(), pool_size, qh, ());
            let buffer = pool.create_buffer(0, w_i32, h_i32, stride_i32, fmt, qh, ());
            frame.copy(&buffer);
            conn.flush()
                .map_err(|e| DesktopError::Wayland(format!("screencopy copy flush failed: {e}")))?;

            let deadline = Instant::now() + SCREENCOPY_TIMEOUT;
            let wait_res = loop {
                if let Err(e) =
                    dispatch_until_event(conn, queue, state, deadline, "screencopy ready")
                {
                    break Err(e);
                }
                let Some(cap) = state.capture.as_ref() else {
                    break Err(DesktopError::Wayland(
                        "internal capture state missing".to_owned(),
                    ));
                };
                if cap.failed {
                    break Err(DesktopError::Wayland(
                        "compositor reported screencopy failure".to_owned(),
                    ));
                }
                if cap.ready {
                    break Ok(());
                }
            };

            let y_invert = state.capture.as_ref().is_some_and(|c| c.y_invert);
            buffer.destroy();
            pool.destroy();
            wait_res?;

            let mut raw = vec![0u8; buf_len];
            let mut file = File::from(memfd);
            file.seek(SeekFrom::Start(0))
                .and_then(|_| file.read_exact(&mut raw))
                .map_err(|e| {
                    DesktopError::Wayland(format!("failed reading screencopy shm buffer: {e}"))
                })?;

            let rgb = convert_shm_to_rgb(&raw, fmt, width, height, stride, y_invert)?;
            let png_bytes = encode_png_rgb(&rgb, width, height)?;
            Ok(Screenshot {
                width,
                height,
                png_bytes,
            })
        }

        fn clipboard_set(
            &self,
            conn: &Connection,
            qh: &QueueHandle<WlState>,
            state: &mut WlState,
            text: String,
            secret: bool,
        ) -> Result<(), DesktopError> {
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err(DesktopError::InvalidArgs(format!(
                    "clipboard text exceeds maximum {MAX_CLIPBOARD_BYTES} bytes"
                )));
            }
            if let Some(old) = state.own_source.take() {
                old.destroy();
            }
            let source = self.data_ctrl_mgr.create_data_source(qh, ());
            source.offer(MIME_UTF8.to_owned());
            source.offer(MIME_UTF8_STRING.to_owned());
            source.offer(MIME_PLAIN.to_owned());
            state.own_clipboard = Some(Arc::from(text.into_bytes()));
            state.own_clipboard_is_secret = secret;
            state.own_source = Some(source.clone());
            self.data_device.set_selection(Some(&source));
            conn.flush().map_err(|e| {
                DesktopError::Wayland(format!("Wayland flush after clipboard set failed: {e}"))
            })
        }

        fn clipboard_get(
            &self,
            conn: &Connection,
            queue: &mut EventQueue<WlState>,
            state: &mut WlState,
        ) -> Result<String, DesktopError> {
            let deadline = Instant::now() + CLIPBOARD_READ_TIMEOUT;
            bounded_roundtrip(conn, queue, state, deadline, "clipboard read")?;

            if let Some(bytes) = &state.own_clipboard {
                if state.own_clipboard_is_secret {
                    return Err(DesktopError::Wayland(
                        "clipboard currently holds an injected secret; refusing to echo it back"
                            .to_owned(),
                    ));
                }
                return String::from_utf8(bytes.to_vec()).map_err(|e| {
                    DesktopError::Wayland(format!("clipboard did not contain valid UTF-8: {e}"))
                });
            }

            let Some(offer) = state.current_offer.clone() else {
                return Ok(String::new());
            };
            let mimes = state
                .offers
                .get(&offer.id().protocol_id())
                .cloned()
                .unwrap_or_default();
            let chosen = [MIME_UTF8, MIME_UTF8_STRING, MIME_PLAIN]
                .into_iter()
                .find(|wanted| mimes.iter().any(|m| m == wanted))
                .map(str::to_owned)
                .or_else(|| mimes.into_iter().find(|m| m.starts_with("text/plain")));
            let Some(mime) = chosen else {
                return Ok(String::new());
            };

            let (read_fd, write_fd) = make_pipe()?;
            offer.receive(mime, write_fd.as_fd());
            conn.flush().map_err(|e| {
                DesktopError::Wayland(format!("Wayland flush after clipboard receive failed: {e}"))
            })?;
            drop(write_fd);

            set_nonblocking(&read_fd)?;
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + CLIPBOARD_READ_TIMEOUT;
            let mut reader = File::from(read_fd);
            let mut reached_eof = false;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let ready = poll_one(reader.as_fd(), remaining)?;
                if !ready {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => {
                        reached_eof = true;
                        break;
                    }
                    Ok(n) => {
                        if out.len().saturating_add(n) > MAX_CLIPBOARD_BYTES {
                            return Err(DesktopError::Wayland(format!(
                                "clipboard content exceeded maximum {MAX_CLIPBOARD_BYTES} bytes"
                            )));
                        }
                        if let Some(chunk) = buf.get(..n) {
                            out.extend_from_slice(chunk);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => {
                        return Err(DesktopError::Wayland(format!(
                            "clipboard pipe read failed: {e}"
                        )));
                    }
                }
            }
            if !reached_eof {
                return Err(DesktopError::Wayland(
                    "timed out waiting for clipboard owner to finish transfer".to_owned(),
                ));
            }
            String::from_utf8(out).map_err(|e| {
                DesktopError::Wayland(format!("clipboard did not contain valid UTF-8: {e}"))
            })
        }
    }

    struct EngineRuntime {
        conn: Connection,
        queue: EventQueue<WlState>,
        qh: QueueHandle<WlState>,
        state: WlState,
        devices: Devices,
    }

    fn engine_main(
        socket: PrivateSocket,
        expected_size: [u32; 2],
        rx: Receiver<Envelope>,
        wake_rx: OwnedFd,
        ready_tx: Sender<Result<[u32; 2], DesktopError>>,
    ) {
        let init = init_engine(&socket, expected_size);
        let EngineRuntime {
            conn,
            mut queue,
            qh,
            mut state,
            mut devices,
        } = match init {
            Ok(rt) => {
                let _ = ready_tx.send(Ok([rt.devices.width, rt.devices.height]));
                rt
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        loop {
            let _ = conn.flush();
            let _ = queue.dispatch_pending(&mut state);

            while let Ok(env) = rx.try_recv() {
                let shutdown = matches!(env.cmd, EngineCmd::Shutdown);
                let res = if shutdown {
                    Ok(EngineReply::Ack("shutdown".to_owned()))
                } else if Instant::now() >= env.deadline {
                    Err(DesktopError::Wayland(
                        "Wayland engine command expired before execution".to_owned(),
                    ))
                } else {
                    handle_cmd(
                        &conn,
                        &mut queue,
                        &qh,
                        &mut state,
                        &mut devices,
                        env.cmd,
                        env.deadline,
                    )
                };
                let _ = env.reply.send(res);
                if shutdown {
                    devices.vkbd.destroy();
                    devices.vptr.destroy();
                    devices.data_device.destroy();
                    if let Some(src) = state.own_source.take() {
                        src.destroy();
                    }
                    let _ = conn.flush();
                    return;
                }
            }

            let Some(guard) = conn.prepare_read() else {
                let _ = queue.dispatch_pending(&mut state);
                continue;
            };
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut fds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_rx.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid stack array of 2 `pollfd` structs.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
            let wl_revents = fds.first().map_or(0, |f| f.revents);
            let wake_revents = fds.get(1).map_or(0, |f| f.revents);
            if rc > 0 && (wl_revents & libc::POLLIN) != 0 {
                match guard.read() {
                    Ok(_) => {
                        let _ = queue.dispatch_pending(&mut state);
                    }
                    Err(WaylandError::Io(ref io))
                        if io.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            } else {
                drop(guard);
                if rc > 0 && (wl_revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                    return;
                }
            }
            if rc > 0 && (wake_revents & libc::POLLIN) != 0 {
                drain_pipe(&wake_rx);
            }
        }
    }

    fn init_engine(
        socket: &PrivateSocket,
        expected_size: [u32; 2],
    ) -> Result<EngineRuntime, DesktopError> {
        let stream = UnixStream::connect(&socket.0).map_err(|e| {
            DesktopError::Wayland(format!(
                "Wayland connect `{}` failed: {e}",
                socket.0.display()
            ))
        })?;
        let conn = Connection::from_socket(stream)
            .map_err(|e| DesktopError::Wayland(format!("Wayland handshake failed: {e}")))?;
        let mut queue: EventQueue<WlState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = WlState::default();

        let display = conn.display();
        let _registry = display.get_registry(&qh, ());
        let deadline = Instant::now() + Duration::from_secs(5);
        bounded_roundtrip(&conn, &mut queue, &mut state, deadline, "registry bind")?;
        bounded_roundtrip(&conn, &mut queue, &mut state, deadline, "output mode")?;

        let output_name = state.globals.output_name.as_deref().unwrap_or("<unnamed>");
        if !output_name.starts_with("HEADLESS-") {
            return Err(DesktopError::Wayland(format!(
                "refusing to drive non-headless output `{output_name}` (expected HEADLESS-*)"
            )));
        }

        let shm = state
            .globals
            .shm
            .clone()
            .ok_or_else(|| DesktopError::Wayland("compositor missing wl_shm".to_owned()))?;
        let seat = state
            .globals
            .seat
            .clone()
            .ok_or_else(|| DesktopError::Wayland("compositor missing wl_seat".to_owned()))?;
        let output = state
            .globals
            .output
            .clone()
            .ok_or_else(|| DesktopError::Wayland("compositor missing wl_output".to_owned()))?;
        let vkbd_mgr = state.globals.vkbd_mgr.clone().ok_or_else(|| {
            DesktopError::Wayland("compositor missing zwp_virtual_keyboard_manager_v1".to_owned())
        })?;
        let vptr_mgr = state.globals.vptr_mgr.clone().ok_or_else(|| {
            DesktopError::Wayland("compositor missing zwlr_virtual_pointer_manager_v1".to_owned())
        })?;
        let screencopy_mgr = state.globals.screencopy_mgr.clone().ok_or_else(|| {
            DesktopError::Wayland("compositor missing zwlr_screencopy_manager_v1".to_owned())
        })?;
        let data_ctrl_mgr = state.globals.data_ctrl_mgr.clone().ok_or_else(|| {
            DesktopError::Wayland("compositor missing zwlr_data_control_manager_v1".to_owned())
        })?;

        let [width, height] = state.globals.output_size.unwrap_or(expected_size);
        let vkbd = vkbd_mgr.create_virtual_keyboard(&seat, &qh, ());
        let vptr = if vptr_mgr.version() >= 2 {
            vptr_mgr.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ())
        } else {
            vptr_mgr.create_virtual_pointer(Some(&seat), &qh, ())
        };
        let data_device = data_ctrl_mgr.get_data_device(&seat, &qh, ());

        let mut devices = Devices {
            shm,
            output,
            vkbd,
            vptr,
            screencopy_mgr,
            data_ctrl_mgr,
            data_device,
            keymap: KeymapState::new(),
            started: Instant::now(),
            width,
            height,
        };
        devices.upload_keymap(&conn, &mut queue, &mut state, deadline)?;
        Ok(EngineRuntime {
            conn,
            queue,
            qh,
            state,
            devices,
        })
    }

    fn handle_cmd(
        conn: &Connection,
        queue: &mut EventQueue<WlState>,
        qh: &QueueHandle<WlState>,
        state: &mut WlState,
        dev: &mut Devices,
        cmd: EngineCmd,
        deadline: Instant,
    ) -> Result<EngineReply, DesktopError> {
        match cmd {
            EngineCmd::Screenshot { region } => {
                let shot = dev.capture_png(conn, queue, qh, state, region)?;
                Ok(EngineReply::Screenshot(shot))
            }
            EngineCmd::Move { x, y } => {
                dev.move_pointer(conn, x, y)?;
                Ok(EngineReply::Ack(format!("moved to [{x}, {y}]")))
            }
            EngineCmd::Click {
                x,
                y,
                button,
                clicks,
            } => {
                dev.move_pointer(conn, x, y)?;
                thread::sleep(Duration::from_millis(12));
                let code = button.evdev_code();
                for i in 0..clicks {
                    let t = dev.now_ms();
                    dev.vptr.button(t, code, wl_pointer::ButtonState::Pressed);
                    dev.vptr.frame();
                    conn.flush().map_err(|e| {
                        DesktopError::Wayland(format!("Wayland flush on button press failed: {e}"))
                    })?;
                    thread::sleep(Duration::from_millis(18));
                    let t2 = dev.now_ms();
                    dev.vptr.button(t2, code, wl_pointer::ButtonState::Released);
                    dev.vptr.frame();
                    conn.flush().map_err(|e| {
                        DesktopError::Wayland(format!(
                            "Wayland flush on button release failed: {e}"
                        ))
                    })?;
                    if i + 1 < clicks {
                        thread::sleep(Duration::from_millis(45));
                    }
                }
                Ok(EngineReply::Ack(format!(
                    "clicked {button:?} x{clicks} at [{x}, {y}]"
                )))
            }
            EngineCmd::Drag { from, to, button } => {
                dev.check_coords(from[0], from[1])?;
                dev.check_coords(to[0], to[1])?;
                dev.move_pointer(conn, from[0], from[1])?;
                thread::sleep(Duration::from_millis(15));
                let code = button.evdev_code();
                dev.vptr
                    .button(dev.now_ms(), code, wl_pointer::ButtonState::Pressed);
                dev.vptr.frame();
                conn.flush().map_err(|e| {
                    DesktopError::Wayland(format!("Wayland flush on drag press failed: {e}"))
                })?;
                let steps: u32 = 10;
                for step in 1..=steps {
                    thread::sleep(Duration::from_millis(16));
                    let x = lerp_u32(from[0], to[0], step, steps);
                    let y = lerp_u32(from[1], to[1], step, steps);
                    dev.move_pointer(conn, x, y)?;
                }
                thread::sleep(Duration::from_millis(40));
                dev.vptr
                    .button(dev.now_ms(), code, wl_pointer::ButtonState::Released);
                dev.vptr.frame();
                conn.flush().map_err(|e| {
                    DesktopError::Wayland(format!("Wayland flush on drag release failed: {e}"))
                })?;
                Ok(EngineReply::Ack(format!(
                    "dragged {button:?} from [{}, {}] to [{}, {}]",
                    from[0], from[1], to[0], to[1]
                )))
            }
            EngineCmd::Scroll {
                x,
                y,
                direction,
                amount,
            } => {
                dev.move_pointer(conn, x, y)?;
                thread::sleep(Duration::from_millis(10));
                let (axis, sign) = match direction {
                    ScrollDir::Up => (wl_pointer::Axis::VerticalScroll, -1i32),
                    ScrollDir::Down => (wl_pointer::Axis::VerticalScroll, 1i32),
                    ScrollDir::Left => (wl_pointer::Axis::HorizontalScroll, -1i32),
                    ScrollDir::Right => (wl_pointer::Axis::HorizontalScroll, 1i32),
                };
                for _ in 0..amount {
                    let t = dev.now_ms();
                    dev.vptr.axis_source(wl_pointer::AxisSource::Wheel);
                    dev.vptr
                        .axis_discrete(t, axis, f64::from(sign) * 15.0, sign);
                    dev.vptr.frame();
                    conn.flush().map_err(|e| {
                        DesktopError::Wayland(format!("Wayland flush on scroll failed: {e}"))
                    })?;
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(EngineReply::Ack(format!(
                    "scrolled {direction:?} {amount} at [{x}, {y}]"
                )))
            }
            EngineCmd::Key { chord } => {
                let stroke = parse_chord(&chord)?;
                dev.send_stroke(conn, stroke)?;
                Ok(EngineReply::Ack(format!("key `{chord}`")))
            }
            EngineCmd::Type { text } => {
                let chars = KeymapState::validate_text(&text)?;
                if chars.len() > MAX_TYPE_CHARS {
                    return Err(DesktopError::InvalidArgs(format!(
                        "`type` text exceeds maximum {MAX_TYPE_CHARS} characters"
                    )));
                }
                let count = chars.len();
                for ch in chars {
                    if Instant::now() >= deadline {
                        return Err(DesktopError::Wayland(
                            "`type` deadline exceeded; stopping input".to_owned(),
                        ));
                    }
                    let stroke = dev.keymap.plan_char(ch);
                    if dev.keymap.needs_upload() {
                        dev.upload_keymap(conn, queue, state, deadline)?;
                    }
                    dev.send_stroke(conn, stroke)?;
                    thread::sleep(Duration::from_millis(8));
                }
                Ok(EngineReply::Ack(format!("typed {count} chars")))
            }
            EngineCmd::ClipboardGet => {
                let text = dev.clipboard_get(conn, queue, state)?;
                Ok(EngineReply::Clipboard(text))
            }
            EngineCmd::ClipboardSet { text, secret } => {
                let chars = text.chars().count();
                dev.clipboard_set(conn, qh, state, text, secret)?;
                let label = if secret {
                    format!("clipboard set from secret ({chars} chars)")
                } else {
                    format!("clipboard set ({chars} chars)")
                };
                Ok(EngineReply::Ack(label))
            }
            EngineCmd::Shutdown => Ok(EngineReply::Ack("shutdown".to_owned())),
        }
    }

    fn dispatch_until_event(
        conn: &Connection,
        queue: &mut EventQueue<WlState>,
        state: &mut WlState,
        deadline: Instant,
        what: &str,
    ) -> Result<(), DesktopError> {
        let dispatched = queue
            .dispatch_pending(state)
            .map_err(|e| DesktopError::Wayland(format!("{what}: Wayland dispatch failed: {e}")))?;
        if dispatched > 0 {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DesktopError::Wayland(format!(
                "timed out waiting for {what}"
            )));
        }
        let Some(guard) = conn.prepare_read() else {
            queue.dispatch_pending(state).map_err(|e| {
                DesktopError::Wayland(format!("{what}: Wayland dispatch failed: {e}"))
            })?;
            return Ok(());
        };
        let ready = poll_one(guard.connection_fd(), remaining)?;
        if !ready {
            drop(guard);
            return Err(DesktopError::Wayland(format!(
                "timed out waiting for {what}"
            )));
        }
        match guard.read() {
            Ok(_) => {
                queue.dispatch_pending(state).map_err(|e| {
                    DesktopError::Wayland(format!("{what}: Wayland dispatch failed: {e}"))
                })?;
                Ok(())
            }
            Err(WaylandError::Io(ref io)) if io.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(DesktopError::Wayland(format!(
                "{what}: Wayland socket read failed: {e}"
            ))),
        }
    }

    fn bounded_roundtrip(
        conn: &Connection,
        queue: &mut EventQueue<WlState>,
        state: &mut WlState,
        deadline: Instant,
        what: &str,
    ) -> Result<(), DesktopError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wayland_client::protocol::wl_callback;

        struct SyncFlag(Arc<AtomicBool>);
        impl Dispatch<wl_callback::WlCallback, SyncFlag> for WlState {
            fn event(
                _: &mut Self,
                _: &wl_callback::WlCallback,
                event: wl_callback::Event,
                flag: &SyncFlag,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if matches!(event, wl_callback::Event::Done { .. }) {
                    flag.0.store(true, Ordering::Release);
                }
            }
        }

        let done = Arc::new(AtomicBool::new(false));
        let qh = queue.handle();
        let _cb = conn.display().sync(&qh, SyncFlag(done.clone()));
        conn.flush()
            .map_err(|e| DesktopError::Wayland(format!("{what}: Wayland flush failed: {e}")))?;
        while !done.load(Ordering::Acquire) {
            dispatch_until_event(conn, queue, state, deadline, what)?;
        }
        Ok(())
    }

    fn lerp_u32(a: u32, b: u32, step: u32, steps: u32) -> u32 {
        let a = i64::from(a);
        let b = i64::from(b);
        let v = a + (b - a) * i64::from(step) / i64::from(steps);
        u32::try_from(v).unwrap_or(0)
    }

    fn convert_shm_to_rgb(
        raw: &[u8],
        format: wl_shm::Format,
        width: u32,
        height: u32,
        stride: u32,
        y_invert: bool,
    ) -> Result<Vec<u8>, DesktopError> {
        let w = usize::try_from(width)
            .map_err(|_| DesktopError::Wayland("width overflow".to_owned()))?;
        let h = usize::try_from(height)
            .map_err(|_| DesktopError::Wayland("height overflow".to_owned()))?;
        let stride = usize::try_from(stride)
            .map_err(|_| DesktopError::Wayland("stride overflow".to_owned()))?;
        let row_bytes = w
            .checked_mul(4)
            .ok_or_else(|| DesktopError::Wayland("row bytes overflow".to_owned()))?;
        if stride < row_bytes {
            return Err(DesktopError::Wayland(format!(
                "invalid stride {stride} < {row_bytes}"
            )));
        }
        let bgr_order = match format {
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => true,
            wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => false,
            other => {
                return Err(DesktopError::Wayland(format!(
                    "unsupported screencopy wl_shm format: {other:?}"
                )));
            }
        };
        let mut rgb = Vec::with_capacity(w.saturating_mul(h).saturating_mul(3));
        for row in 0..h {
            let src_row = if y_invert { h - 1 - row } else { row };
            let start = src_row
                .checked_mul(stride)
                .ok_or_else(|| DesktopError::Wayland("row offset overflow".to_owned()))?;
            let end = start
                .checked_add(row_bytes)
                .ok_or_else(|| DesktopError::Wayland("row end overflow".to_owned()))?;
            let slice = raw.get(start..end).ok_or_else(|| {
                DesktopError::Wayland("screencopy buffer shorter than stride*height".to_owned())
            })?;
            for px in slice.as_chunks::<4>().0 {
                if bgr_order {
                    rgb.push(px[2]);
                    rgb.push(px[1]);
                    rgb.push(px[0]);
                } else {
                    rgb.push(px[0]);
                    rgb.push(px[1]);
                    rgb.push(px[2]);
                }
            }
        }
        Ok(rgb)
    }

    fn encode_png_rgb(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DesktopError> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| DesktopError::Wayland(format!("PNG header encode failed: {e}")))?;
        writer
            .write_image_data(rgb)
            .map_err(|e| DesktopError::Wayland(format!("PNG image data encode failed: {e}")))?;
        writer
            .finish()
            .map_err(|e| DesktopError::Wayland(format!("PNG finish failed: {e}")))?;
        Ok(out)
    }

    fn create_memfd(name: &str, contents: &[u8]) -> Result<OwnedFd, DesktopError> {
        let fd = create_sized_memfd(name, contents.len())?;
        let mut file = File::from(fd);
        file.write_all(contents)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .map_err(|e| DesktopError::Wayland(format!("memfd `{name}` write failed: {e}")))?;
        Ok(OwnedFd::from(file))
    }

    fn create_sized_memfd(name: &str, size: usize) -> Result<OwnedFd, DesktopError> {
        let c_name = std::ffi::CString::new(name)
            .map_err(|_| DesktopError::Wayland("memfd name contained NUL".to_owned()))?;
        // SAFETY: `memfd_create` syscall with a valid NUL-terminated string and `MFD_CLOEXEC`.
        let raw = unsafe {
            libc::syscall(
                libc::SYS_memfd_create,
                c_name.as_ptr(),
                libc::MFD_CLOEXEC as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(DesktopError::Wayland(format!(
                "memfd_create `{name}` failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `raw` is a newly created valid fd owned by us.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        let len = libc::off_t::try_from(size)
            .map_err(|_| DesktopError::Wayland("memfd size overflow".to_owned()))?;
        // SAFETY: `fd` is open and valid.
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), len) };
        if rc < 0 {
            return Err(DesktopError::Wayland(format!(
                "ftruncate memfd `{name}` failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(fd)
    }

    fn make_pipe() -> Result<(OwnedFd, OwnedFd), DesktopError> {
        let mut fds = [-1i32; 2];
        // SAFETY: valid 2-element int array passed to `pipe2`.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc < 0 {
            return Err(DesktopError::Wayland(format!(
                "pipe2 failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: both fds were just created by `pipe2`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((read_fd, write_fd))
    }

    fn set_nonblocking(fd: &OwnedFd) -> Result<(), DesktopError> {
        // SAFETY: `fd` is a valid open file descriptor.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(DesktopError::Wayland(format!(
                "fcntl F_GETFL failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `fd` is a valid open file descriptor.
        let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(DesktopError::Wayland(format!(
                "fcntl F_SETFL failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn signal_pipe(fd: &OwnedFd) {
        let byte = [1u8];
        // SAFETY: writing 1 byte to a valid non-blocking pipe fd; EAGAIN means already signaled.
        let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }

    fn drain_pipe(fd: &OwnedFd) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: reading from a valid non-blocking pipe fd.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn poll_one(fd: BorrowedFd<'_>, timeout: Duration) -> Result<bool, DesktopError> {
        let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid single pollfd struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc < 0 {
            return Err(DesktopError::Wayland(format!(
                "poll failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0)
    }
}

#[cfg(target_os = "linux")]
pub use linux::{EngineCmd, EngineHandle, EngineReply, PrivateSocket, Screenshot};
