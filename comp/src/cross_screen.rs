// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Private same-UID Unix socket IPC for CrossScreen wired/trusted input control & Phase 2 controlled video tap:
//! - Input socket: `$XDG_RUNTIME_DIR/bunt-cross-screen.sock` (`0600`, `SO_PEERCRED` same-UID verified).
//! - Controlled video tap socket: `$XDG_RUNTIME_DIR/bunt-cross-screen-video.sock` (`0600`, `SO_PEERCRED` same-UID verified).
//! - Network, mTLS, pairing, and JPEG encoding live strictly outside `bunt-comp` in user-space `cross-screen-daemon`.
//! - Uses `crate::mirror::Capture` incremental GPU damage tracking + GPU downscaling to target even dimensions
//!   (`1152x720` / `720x1152` or `1472x920`), capacity-1 drop-oldest frame mailbox, and synchronous `BCSV` stop on
//!   screen lock, sleep, or `auth_dialog_open()` BEFORE reading any protected pixels.

use std::{
    collections::BTreeSet,
    fs,
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::{Axis, AxisSource, ButtonState},
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
        },
    },
    input::{
        keyboard::Keycode,
        pointer::{AxisFrame, ButtonEvent},
    },
    output::Output,
    reexports::calloop::{
        Interest, LoopHandle, Mode, PostAction, RegistrationToken,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Point, Rectangle, SERIAL_COUNTER, Size, Transform},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use crate::{
    keyboard_kind::EVDEV_OFFSET,
    mirror::Capture,
    render::OutputRenderElements,
    state::BuntState,
};

pub const SOCKET_FILENAME: &str = "bunt-cross-screen.sock";
pub const VIDEO_SOCKET_FILENAME: &str = "bunt-cross-screen-video.sock";
pub const GREETER_SOCKET_DIR: &str = "/run/buntos/cross-screen";
pub const GREETER_SOCKET_FILENAME: &str = "greeter.sock";
pub const GREETER_SOCKET_ENV: &str = "BUNT_CROSS_SCREEN_GREETER_SOCKET";
pub const TRUSTED_CROSS_SCREEN_GROUP: &str = "bunt-cross-screen";
const MAX_LINE_BYTES: usize = 16_384;
const BCSV_MAGIC: [u8; 4] = *b"BCSV";
const BCSV_HEADER_BYTES: usize = 40;
const BCSV_KIND_RGBA_FRAME: u8 = 1;
const BCSV_KIND_STOPPED: u8 = 2;
const CLEAR_BG: [f32; 4] = [0.08, 0.08, 0.10, 1.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl MouseButtonKind {
    pub fn evdev_code(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
            Self::Back => 0x113,
            Self::Forward => 0x114,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnterRejectReason {
    ScreenLocked,
    AuthDialog,
    TouchActive,
    Busy,
    LayoutStale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeReason {
    ScreenLocked,
    AuthDialog,
    Sleep,
    TouchOverride,
    LocalStop,
    LeaseExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoStopCode {
    ScreenLocked = 1,
    AuthDialog = 2,
    Sleep = 3,
    UserStop = 5,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CompositorVideoIpcCommand {
    StartStream { max_edge: u16, fps: u8 },
    RequestKeyframe,
    StopStream,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CompositorIpcRequest {
    Snapshot,
    EnterSession { x: f64, y: f64, lease_ms: u64 },
    RenewLease { lease_ms: u64 },
    SetActive { active: bool, lease_ms: u64 },
    Warp { x: f64, y: f64 },
    MoveAbs { x: f64, y: f64 },
    MoveRel { dx: f64, dy: f64 },
    Button { button: MouseButtonKind, pressed: bool },
    Scroll { dx: f64, dy: f64, is_stop: bool },
    Key { evdev_code: u32, pressed: bool },
    Revoke,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositorIpcStateDto {
    pub output_width: i32,
    pub output_height: i32,
    pub portrait: bool,
    pub pointer_x: f64,
    pub pointer_y: f64,
    pub screen_locked: bool,
    pub auth_dialog_open: bool,
    pub touch_active: bool,
    pub pointer_grabbed_by_local: bool,
    pub remote_active: bool,
    pub latched_revoke_reason: Option<RevokeReason>,
    #[serde(default)]
    pub active_file_dnd: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "resp", rename_all = "snake_case")]
pub enum CompositorIpcResponse {
    Snapshot {
        state: CompositorIpcStateDto,
    },
    Entered {
        ok: bool,
        x: f64,
        y: f64,
        reject_reason: Option<EnterRejectReason>,
    },
    Warped {
        x: f64,
        y: f64,
    },
    Moved {
        final_x: f64,
        final_y: f64,
        residual_dx: f64,
        residual_dy: f64,
        output_width: i32,
        output_height: i32,
        applied: bool,
        revoked_reason: Option<RevokeReason>,
    },
    Applied {
        applied: bool,
        revoked_reason: Option<RevokeReason>,
    },
    Ok,
    Error {
        message: String,
    },
}

fn should_reuse_lease_timer(timer_wakeup: Option<Instant>, new_deadline: Instant) -> bool {
    timer_wakeup.is_some_and(|wake| wake <= new_deadline)
}

pub const fn should_forward_union_transition(
    pressed: bool,
    was_held_by_this_source: bool,
    is_held_by_other_source: bool,
) -> bool {
    if pressed {
        !was_held_by_this_source && !is_held_by_other_source
    } else {
        was_held_by_this_source && !is_held_by_other_source
    }
}

pub fn compute_even_video_dimensions(src_w: u32, src_h: u32, max_edge: u16) -> (u16, u16) {
    if src_w == 0 || src_h == 0 || max_edge < 2 {
        return (2, 2);
    }
    let cap = u32::from(max_edge);
    let longest = src_w.max(src_h);
    let (raw_w, raw_h) = if longest <= cap {
        (src_w, src_h)
    } else {
        let w = ((u64::from(src_w) * u64::from(cap) + u64::from(longest) / 2)
            / u64::from(longest)) as u32;
        let h = ((u64::from(src_h) * u64::from(cap) + u64::from(longest) / 2)
            / u64::from(longest)) as u32;
        (w, h)
    };
    let even_w = (raw_w.max(2) & !1).min(u32::from(u16::MAX) & !1) as u16;
    let even_h = (raw_h.max(2) & !1).min(u32::from(u16::MAX) & !1) as u16;
    (even_w, even_h)
}

#[allow(clippy::too_many_arguments)]
pub fn encode_bcsv_header(
    kind: u8,
    stop_code: u8,
    portrait: bool,
    frame_seq: u64,
    capture_mono_ms: u64,
    frame_width: u16,
    frame_height: u16,
    logical_width: u16,
    logical_height: u16,
    dropped_frames: u32,
    payload_len: u32,
) -> [u8; BCSV_HEADER_BYTES] {
    let mut out = [0u8; BCSV_HEADER_BYTES];
    out[0..4].copy_from_slice(&BCSV_MAGIC);
    out[4] = kind;
    out[5] = stop_code;
    out[6] = u8::from(portrait);
    out[7] = 0;
    out[8..16].copy_from_slice(&frame_seq.to_be_bytes());
    out[16..24].copy_from_slice(&capture_mono_ms.to_be_bytes());
    out[24..26].copy_from_slice(&frame_width.to_be_bytes());
    out[26..28].copy_from_slice(&frame_height.to_be_bytes());
    out[28..30].copy_from_slice(&logical_width.to_be_bytes());
    out[30..32].copy_from_slice(&logical_height.to_be_bytes());
    out[32..36].copy_from_slice(&dropped_frames.to_be_bytes());
    out[36..40].copy_from_slice(&payload_len.to_be_bytes());
    out
}

enum OutboundVideoItem {
    Frame {
        header: [u8; BCSV_HEADER_BYTES],
        rgba: Vec<u8>,
    },
    Stop(VideoStopCode),
}

struct LatestVideoMailbox {
    state: Mutex<(Option<OutboundVideoItem>, bool)>,
    cv: Condvar,
    dropped: AtomicU32,
    peer_closed: AtomicBool,
}

impl LatestVideoMailbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, false)),
            cv: Condvar::new(),
            dropped: AtomicU32::new(0),
            peer_closed: AtomicBool::new(false),
        })
    }

    fn push_frame_dropping_oldest(&self, header: [u8; BCSV_HEADER_BYTES], rgba: Vec<u8>) {
        let mut g = self.state.lock().unwrap();
        if g.1 {
            return;
        }
        if matches!(g.0, Some(OutboundVideoItem::Frame { .. })) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        g.0 = Some(OutboundVideoItem::Frame { header, rgba });
        self.cv.notify_one();
    }

    fn close_with_stop(&self, stop: Option<VideoStopCode>) {
        let mut g = self.state.lock().unwrap();
        if let Some(code) = stop {
            g.0 = Some(OutboundVideoItem::Stop(code));
        } else {
            g.0 = None;
        }
        g.1 = true;
        self.cv.notify_all();
    }
}

struct ActiveVideoTap {
    max_edge: u16,
    fps: u8,
    force_keyframe: bool,
    pending_frame: bool,
    last_captured_at: Option<Instant>,
    frame_seq: u64,
    source_capture: Option<Capture>,
    scaled_target: Option<(Size<i32, Physical>, GlesTexture, OutputDamageTracker)>,
    mailbox: Arc<LatestVideoMailbox>,
    control_token: Option<RegistrationToken>,
    ctrl_rx_buf: Vec<u8>,
    writer_handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub struct CrossScreenState {
    is_greeter: bool,
    active: bool,
    remote_held_xkb_keys: BTreeSet<u32>,
    remote_held_buttons: BTreeSet<u32>,
    remote_scroll_target: Option<WlSurface>,
    remote_screenshot_drag: bool,
    lease_deadline: Option<Instant>,
    lease_timer_wakeup: Option<Instant>,
    lease_generation: u64,
    latched_revoke_reason: Option<RevokeReason>,
    client_token: Option<RegistrationToken>,
    rx_buf: Vec<u8>,
    socket_path: Option<PathBuf>,
    video_socket_path: Option<PathBuf>,
    video_tap: Option<ActiveVideoTap>,
}

impl CrossScreenState {
    // A revoke on a readable socket may precede an expired timer in the
    // same calloop batch. Let that timer drain without touching a new lease.
    fn invalidate_lease(&mut self) {
        self.lease_deadline = None;
        self.lease_timer_wakeup = None;
    }

    fn next_lease_timer(&mut self, deadline: Instant) -> u64 {
        self.lease_generation = self.lease_generation.wrapping_add(1);
        self.lease_timer_wakeup = Some(deadline);
        self.lease_generation
    }

    fn current_lease_timer(&self, generation: u64) -> bool {
        self.lease_timer_wakeup.is_some() && self.lease_generation == generation
    }

    pub fn is_greeter(&self) -> bool {
        self.is_greeter
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn has_remote_key(&self, raw_xkb: u32) -> bool {
        self.remote_held_xkb_keys.contains(&raw_xkb)
    }

    pub fn has_remote_button(&self, button: u32) -> bool {
        self.remote_held_buttons.contains(&button)
    }

    pub(crate) fn has_remote_holds(&self) -> bool {
        !self.remote_held_xkb_keys.is_empty()
            || !self.remote_held_buttons.is_empty()
            || self.remote_scroll_target.is_some()
            || self.remote_screenshot_drag
    }

    pub fn has_active_video_tap(&self) -> bool { self.video_tap.is_some() }

    pub fn wants_video_frame(&self) -> bool {
        !self.is_greeter
            && self.video_tap.as_ref().is_some_and(|tap| {
                !tap.mailbox.peer_closed.load(Ordering::Relaxed)
                    && (tap.pending_frame || tap.force_keyframe)
            })
    }

    fn resolve_control_socket_path(is_greeter: bool) -> Option<(PathBuf, bool)> {
        if is_greeter {
            if let Some(explicit) = std::env::var_os(GREETER_SOCKET_ENV)
                && !explicit.is_empty()
            {
                return Some((PathBuf::from(explicit), true));
            }
            let shared_dir = std::path::Path::new(GREETER_SOCKET_DIR);
            if shared_dir.is_dir() {
                return Some((shared_dir.join(GREETER_SOCKET_FILENAME), true));
            }
        }
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|d| (PathBuf::from(d).join(SOCKET_FILENAME), false))
    }

    pub fn start(loop_handle: &LoopHandle<'static, BuntState>, is_greeter: bool) -> Self {
        let mut base = Self::default();
        base.is_greeter = is_greeter;
        let Some((sock_path, allow_trusted_group)) = Self::resolve_control_socket_path(is_greeter)
        else {
            return base;
        };

        let listener = match bind_restricted_unix_listener(&sock_path, allow_trusted_group) {
            Ok(l) => l,
            Err(err) => {
                tracing::warn!("cross-screen: failed to bind {}: {err}", sock_path.display());
                return base;
            }
        };
        if let Err(err) = listener.set_nonblocking(true) {
            tracing::warn!("cross-screen: set_nonblocking failed: {err}");
            let _ = fs::remove_file(&sock_path);
            return base;
        }

        let res = loop_handle.insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => state.accept_cross_screen_client(stream),
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) => {
                            tracing::warn!("cross-screen: accept error: {err}");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        );
        if let Err(err) = res {
            tracing::warn!("cross-screen: failed to register listener source: {}", err.error);
            let _ = fs::remove_file(&sock_path);
            return base;
        }

        base.socket_path = Some(sock_path);

        // Video tap socket is NEVER bound on the greeter compositor (pixels stay strictly private).
        if !is_greeter
            && let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        {
            let video_sock_path = runtime_dir.join(VIDEO_SOCKET_FILENAME);
            match bind_restricted_unix_listener(&video_sock_path, false) {
                Ok(vlistener) => {
                    if vlistener.set_nonblocking(true).is_ok() {
                        if loop_handle
                            .insert_source(
                                Generic::new(vlistener, Interest::READ, Mode::Level),
                                |_, vlistener, state| {
                                    loop {
                                        match vlistener.accept() {
                                            Ok((stream, _)) => {
                                                state.accept_cross_screen_video_client(stream)
                                            }
                                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                                break;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    Ok(PostAction::Continue)
                                },
                            )
                            .is_ok()
                        {
                            base.video_socket_path = Some(video_sock_path);
                        } else {
                            let _ = fs::remove_file(&video_sock_path);
                        }
                    } else {
                        let _ = fs::remove_file(&video_sock_path);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "cross-screen: failed to bind video socket {}: {err}",
                        video_sock_path.display()
                    );
                }
            }
        }

        base
    }
}

impl Drop for CrossScreenState {
    fn drop(&mut self) {
        if let Some(mut tap) = self.video_tap.take() {
            tap.mailbox.close_with_stop(None);
            if let Some(h) = tap.writer_handle.take() {
                let _ = h.join();
            }
        }
        if let Some(p) = &self.socket_path {
            let _ = fs::remove_file(p);
        }
        if let Some(vp) = &self.video_socket_path {
            let _ = fs::remove_file(vp);
        }
    }
}

fn bind_restricted_unix_listener(
    sock_path: &std::path::Path,
    allow_trusted_group: bool,
) -> std::io::Result<UnixListener> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    match fs::symlink_metadata(sock_path) {
        Ok(existing) => {
            if !existing.file_type().is_socket() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to unlink non-socket at {}",
                        sock_path.display()
                    ),
                ));
            }
            fs::remove_file(sock_path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let prev_umask = unsafe { libc::umask(0o177) };
    let bind_res = UnixListener::bind(sock_path);
    unsafe {
        libc::umask(prev_umask);
    }
    let listener = bind_res?;

    let c_path = CString::new(sock_path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in socket path")
    })?;
    let euid = unsafe { libc::geteuid() };
    let bound_meta = fs::symlink_metadata(sock_path)?;
    if !bound_meta.file_type().is_socket() || bound_meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bound unix socket metadata mismatch",
        ));
    }

    let path_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if path_fd < 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_file(sock_path);
        return Err(err);
    }

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _fd_guard = FdGuard(path_fd);

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(path_fd, &raw mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK
        || st.st_uid != euid
        || st.st_dev != bound_meta.dev()
        || st.st_ino != bound_meta.ino()
    {
        let _ = fs::remove_file(sock_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "O_PATH inode verification failed on unix socket",
        ));
    }

    let proc_fd_path = CString::new(format!("/proc/self/fd/{path_fd}")).unwrap();
    if unsafe { libc::chmod(proc_fd_path.as_ptr(), 0o600) } != 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_file(sock_path);
        return Err(err);
    }

    if allow_trusted_group && let Some(gid) = lookup_group_gid(TRUSTED_CROSS_SCREEN_GROUP) {
        let empty = c"";
        let chown_rc = unsafe {
            libc::fchownat(
                path_fd,
                empty.as_ptr(),
                u32::MAX,
                gid,
                libc::AT_EMPTY_PATH,
            )
        };
        if chown_rc == 0 {
            let mut st_after: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(path_fd, &raw mut st_after) } == 0
                && (st_after.st_mode & libc::S_IFMT) == libc::S_IFSOCK
                && st_after.st_uid == euid
                && st_after.st_gid == gid
            {
                let _ = unsafe { libc::chmod(proc_fd_path.as_ptr(), 0o660) };
            }
        }
    }
    Ok(listener)
}

fn read_peer_ucred(stream: &UnixStream) -> Option<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc == 0 && len == std::mem::size_of::<libc::ucred>() as libc::socklen_t {
        Some(cred)
    } else {
        None
    }
}

fn read_peer_supplementary_groups(stream: &UnixStream) -> Option<Vec<libc::gid_t>> {
    const SO_PEERGROUPS_OPT: libc::c_int = 59;
    let elem_bytes = std::mem::size_of::<libc::gid_t>();
    let mut groups = vec![0 as libc::gid_t; 32];
    let mut byte_len = (groups.len() * elem_bytes) as libc::socklen_t;
    let mut rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERGROUPS_OPT,
            groups.as_mut_ptr().cast(),
            &raw mut byte_len,
        )
    };
    if rc != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ERANGE)
        && (byte_len as usize) <= 1024 * elem_bytes
    {
        let needed = (byte_len as usize) / elem_bytes;
        groups.resize(needed.max(1), 0);
        rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_PEERGROUPS_OPT,
                groups.as_mut_ptr().cast(),
                &raw mut byte_len,
            )
        };
    }
    if rc == 0 {
        groups.truncate((byte_len as usize) / elem_bytes);
        Some(groups)
    } else {
        None
    }
}

pub fn verify_same_uid_peer(stream: &UnixStream) -> bool {
    read_peer_ucred(stream).is_some_and(|cred| cred.uid == unsafe { libc::geteuid() })
}

pub fn verify_control_peer(stream: &UnixStream, is_greeter: bool) -> bool {
    let Some(cred) = read_peer_ucred(stream) else {
        return false;
    };
    if cred.uid == unsafe { libc::geteuid() } {
        return true;
    }
    if is_greeter {
        let Some(trusted_gid) = lookup_group_gid(TRUSTED_CROSS_SCREEN_GROUP) else {
            return false;
        };
        let supp = read_peer_supplementary_groups(stream).unwrap_or_default();
        return is_authorized_greeter_peer_kernel_groups(
            cred.uid,
            cred.gid,
            &supp,
            trusted_gid,
        );
    }
    false
}

fn is_authorized_greeter_peer_kernel_groups(
    uid: libc::uid_t,
    primary_gid: libc::gid_t,
    supplementary_gids: &[libc::gid_t],
    trusted_gid: libc::gid_t,
) -> bool {
    if !(1000..60_000).contains(&uid) {
        return false;
    }
    primary_gid == trusted_gid || supplementary_gids.contains(&trusted_gid)
}

fn lookup_group_gid(group_name: &str) -> Option<libc::gid_t> {
    use std::ffi::CString;
    let c_name = CString::new(group_name).ok()?;
    let mut buf_len = 4096usize;
    while buf_len <= 65_536 {
        let mut buf = vec![0u8; buf_len];
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut res: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrnam_r(
                c_name.as_ptr(),
                &raw mut grp,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut res,
            )
        };
        if rc == 0 {
            return (!res.is_null()).then_some(grp.gr_gid);
        }
        if rc == libc::ERANGE {
            buf_len *= 2;
            continue;
        }
        return None;
    }
    None
}

impl BuntState {
    fn accept_cross_screen_video_client(&mut self, stream: UnixStream) {
        if self.cross_screen.is_greeter || !verify_same_uid_peer(&stream) {
            tracing::warn!("cross-screen-video: rejected peer (greeter or mismatched UID)");
            return;
        }
        self.cross_screen_stop_video_stream(None);

        if self.idle.sleeping {
            let _ = write_immediate_video_stop(stream, VideoStopCode::Sleep);
            return;
        }
        if self.session_lock.is_locked() {
            let _ = write_immediate_video_stop(stream, VideoStopCode::ScreenLocked);
            return;
        }
        if self.auth_dialog_open() {
            let _ = write_immediate_video_stop(stream, VideoStopCode::AuthDialog);
            return;
        }

        let Ok(mut writer_sock) = stream.try_clone() else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let _ = writer_sock.set_write_timeout(Some(Duration::from_millis(250)));

        let mailbox = LatestVideoMailbox::new();
        let mb_writer = Arc::clone(&mailbox);
        let Ok(writer_handle) = thread::Builder::new()
            .name("bunt-cs-video-tx".into())
            .spawn(move || {
                loop {
                    let item = {
                        let mut g = mb_writer.state.lock().unwrap();
                        while g.0.is_none() && !g.1 {
                            g = mb_writer.cv.wait(g).unwrap();
                        }
                        if let Some(it) = g.0.take() {
                            it
                        } else {
                            break;
                        }
                    };
                    match item {
                        OutboundVideoItem::Frame { header, rgba } => {
                            if writer_sock.write_all(&header).is_err()
                                || writer_sock.write_all(&rgba).is_err()
                                || writer_sock.flush().is_err()
                            {
                                mb_writer.peer_closed.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                        OutboundVideoItem::Stop(code) => {
                            let hdr = encode_bcsv_header(
                                BCSV_KIND_STOPPED,
                                code as u8,
                                false,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                            );
                            let _ = writer_sock.write_all(&hdr);
                            let _ = writer_sock.flush();
                            break;
                        }
                    }
                }
                mb_writer.peer_closed.store(true, Ordering::Relaxed);
            })
        else {
            return;
        };

        let mut tap = ActiveVideoTap {
            max_edge: 1152,
            fps: 30,
            force_keyframe: false,
            pending_frame: false,
            last_captured_at: None,
            frame_seq: 0,
            source_capture: None,
            scaled_target: None,
            mailbox,
            control_token: None,
            ctrl_rx_buf: Vec::new(),
            writer_handle: Some(writer_handle),
        };

        match self.loop_handle.insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            |_, stream, state| {
                let sock = unsafe { stream.get_mut() };
                let mut buf = [0u8; 1024];
                loop {
                    match sock.read(&mut buf) {
                        Ok(0) => {
                            if let Some(mut t) = state.cross_screen.video_tap.take() {
                                t.control_token = None;
                                t.mailbox.close_with_stop(None);
                                if let Some(h) = t.writer_handle.take() {
                                    let _ = h.join();
                                }
                            }
                            return Ok(PostAction::Remove);
                        }
                        Ok(n) => {
                            let Some(active_tap) = state.cross_screen.video_tap.as_mut() else {
                                return Ok(PostAction::Remove);
                            };
                            active_tap.ctrl_rx_buf.extend_from_slice(&buf[..n]);
                            if active_tap.ctrl_rx_buf.len() > 4096 {
                                state.cross_screen_stop_video_stream(None);
                                return Ok(PostAction::Remove);
                            }
                            let mut trigger_redraw = false;
                            let mut stop_requested = false;
                            while let Some(pos) =
                                active_tap.ctrl_rx_buf.iter().position(|&b| b == b'\n')
                            {
                                let line: Vec<u8> = active_tap.ctrl_rx_buf.drain(..=pos).collect();
                                if let Ok(cmd) =
                                    serde_json::from_slice::<CompositorVideoIpcCommand>(&line)
                                {
                                    match cmd {
                                        CompositorVideoIpcCommand::StartStream {
                                            max_edge,
                                            fps,
                                        } => {
                                            active_tap.max_edge = max_edge.clamp(320, 2944);
                                            active_tap.fps = fps.clamp(5, 60);
                                            active_tap.force_keyframe = true;
                                            active_tap.scaled_target = None;
                                            trigger_redraw = true;
                                        }
                                        CompositorVideoIpcCommand::RequestKeyframe => {
                                            active_tap.force_keyframe = true;
                                            trigger_redraw = true;
                                        }
                                        CompositorVideoIpcCommand::StopStream => {
                                            stop_requested = true;
                                        }
                                    }
                                }
                            }
                            if stop_requested {
                                if let Some(mut t) = state.cross_screen.video_tap.take() {
                                    t.control_token = None;
                                    t.mailbox.close_with_stop(Some(VideoStopCode::UserStop));
                                    if let Some(h) = t.writer_handle.take() {
                                        let _ = h.join();
                                    }
                                }
                                return Ok(PostAction::Remove);
                            }
                            if trigger_redraw {
                                state.queue_redraw_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if let Some(mut t) = state.cross_screen.video_tap.take() {
                                t.control_token = None;
                                t.mailbox.close_with_stop(None);
                                if let Some(h) = t.writer_handle.take() {
                                    let _ = h.join();
                                }
                            }
                            return Ok(PostAction::Remove);
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        ) {
            Ok(tok) => {
                tap.control_token = Some(tok);
                self.cross_screen.video_tap = Some(tap);
            }
            Err(_) => {
                tap.mailbox.close_with_stop(None);
                if let Some(h) = tap.writer_handle.take() {
                    let _ = h.join();
                }
            }
        }
    }

    pub(crate) fn cross_screen_stop_video_stream(&mut self, stop_code: Option<VideoStopCode>) {
        let Some(mut tap) = self.cross_screen.video_tap.take() else {
            return;
        };
        if let Some(tok) = tap.control_token.take() {
            self.loop_handle.remove(tok);
        }
        tap.mailbox.close_with_stop(stop_code);
        if let Some(h) = tap.writer_handle.take() {
            let _ = h.join();
        }
    }

    pub(crate) fn check_cross_screen_video_guard(&mut self) {
        if self.cross_screen.video_tap.is_none() {
            return;
        }
        if self.idle.sleeping {
            self.cross_screen_stop_video_stream(Some(VideoStopCode::Sleep));
            return;
        }
        if self.cross_screen.is_greeter || self.session_lock.is_locked() {
            self.cross_screen_stop_video_stream(Some(VideoStopCode::ScreenLocked));
            return;
        }
        if self.auth_dialog_open() {
            self.cross_screen_stop_video_stream(Some(VideoStopCode::AuthDialog));
            return;
        }
        let peer_gone = self
            .cross_screen
            .video_tap
            .as_ref()
            .is_some_and(|t| t.mailbox.peer_closed.load(Ordering::Relaxed));
        if peer_gone {
            self.cross_screen_stop_video_stream(None);
        }
    }
}

impl CrossScreenState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn capture_video_frame(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &Output,
        elements: &[&OutputRenderElements],
        is_primary_output: bool,
        protected_blocked: bool,
        logical_w: i32,
        logical_h: i32,
        capture_mono_ms: u64,
    ) {
        if self.is_greeter || !is_primary_output || protected_blocked {
            return;
        }
        let Some(mode) = output.current_mode() else {
            return;
        };
        let scale = output.current_scale().fractional_scale();
        let phys_size = output.current_transform().transform_size(mode.size);

        let Some(tap) = self.video_tap.as_mut() else {
            return;
        };
        if tap.mailbox.peer_closed.load(Ordering::Relaxed) {
            return;
        }
        if !tap.force_keyframe && tap.frame_seq == 0 {
            return;
        }

        let now = Instant::now();
        let interval = Duration::from_secs(1) / u32::from(tap.fps.clamp(5, 60));
        if !tap.force_keyframe
            && tap
                .last_captured_at
                .is_some_and(|at| now.saturating_duration_since(at) < interval)
        {
            tap.pending_frame = true;
            return;
        }
        tap.pending_frame = false;

        if !tap
            .source_capture
            .as_ref()
            .is_some_and(|c| c.fits(phys_size, scale))
        {
            tap.source_capture = Capture::new(renderer, phys_size, scale).ok();
            tap.scaled_target = None;
        }
        let Some(src_capture) = tap.source_capture.as_mut() else {
            return;
        };
        let changed = match src_capture.draw(renderer, elements, CLEAR_BG, None) {
            Ok(ch) => ch,
            Err(_) => {
                tap.source_capture = None;
                return;
            }
        };
        if !changed && !tap.force_keyframe {
            return;
        }

        let (fw, fh) = compute_even_video_dimensions(
            phys_size.w.max(2) as u32,
            phys_size.h.max(2) as u32,
            tap.max_edge,
        );
        let scaled_phys = Size::<i32, Physical>::from((i32::from(fw), i32::from(fh)));
        let scaled_buf = scaled_phys.to_logical(1).to_buffer(1, Transform::Normal);

        if !tap
            .scaled_target
            .as_ref()
            .is_some_and(|(sz, _, _)| *sz == scaled_phys)
        {
            if let Ok(tex) = renderer.create_buffer(Fourcc::Abgr8888, scaled_buf) {
                let dt = OutputDamageTracker::new(scaled_phys, 1.0, Transform::Normal);
                tap.scaled_target = Some((scaled_phys, tex, dt));
            } else {
                return;
            }
        }
        let Some((_, scaled_tex, scaled_dt)) = tap.scaled_target.as_mut() else {
            return;
        };

        let mirror_elem = OutputRenderElements::Mirror(src_capture.element(scaled_phys));
        let mirror_slice = [mirror_elem];
        let mapping = {
            let Ok(mut fb) = renderer.bind(scaled_tex) else {
                return;
            };
            if scaled_dt
                .render_output(renderer, &mut fb, 0, &mirror_slice, CLEAR_BG)
                .is_err()
            {
                return;
            }
            let Ok(m) =
                renderer.copy_framebuffer(&fb, Rectangle::from_size(scaled_buf), Fourcc::Abgr8888)
            else {
                return;
            };
            m
        };
        let Ok(pixels) = renderer.map_texture(&mapping) else {
            return;
        };
        let expected_len = usize::from(fw) * usize::from(fh) * 4;
        if pixels.len() < expected_len {
            return;
        }
        let rgba = pixels[..expected_len].to_vec();

        tap.force_keyframe = false;
        tap.last_captured_at = Some(now);
        tap.frame_seq = tap.frame_seq.saturating_add(1);
        let portrait = logical_h > logical_w;
        let dropped = tap.mailbox.dropped.load(Ordering::Relaxed);
        let hdr = encode_bcsv_header(
            BCSV_KIND_RGBA_FRAME,
            0,
            portrait,
            tap.frame_seq,
            capture_mono_ms,
            fw,
            fh,
            logical_w.min(i32::from(u16::MAX)) as u16,
            logical_h.min(i32::from(u16::MAX)) as u16,
            dropped,
            expected_len as u32,
        );
        tap.mailbox.push_frame_dropping_oldest(hdr, rgba);
    }

}

impl BuntState {
    fn accept_cross_screen_client(&mut self, stream: UnixStream) {
        if !verify_control_peer(&stream, self.cross_screen.is_greeter) {
            tracing::warn!("cross-screen: rejected unauthorized peer on control socket");
            return;
        }
        if stream.set_nonblocking(true).is_err() {
            return;
        }

        if let Some(old_tok) = self.cross_screen.client_token.take() {
            self.loop_handle.remove(old_tok);
            self.cross_screen_release_holds_and_deactivate(None);
        }
        self.cross_screen.rx_buf.clear();

        match self.loop_handle.insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            |_, stream, state| {
                let sock = unsafe { stream.get_mut() };
                let mut chunk = [0u8; 4096];
                loop {
                    match sock.read(&mut chunk) {
                        Ok(0) => {
                            state.cross_screen.client_token = None;
                            state.cross_screen.rx_buf.clear();
                            state.cross_screen_release_holds_and_deactivate(None);
                            return Ok(PostAction::Remove);
                        }
                        Ok(n) => {
                            state.cross_screen.rx_buf.extend_from_slice(&chunk[..n]);
                            if state.cross_screen.rx_buf.len() > MAX_LINE_BYTES * 2 {
                                state.cross_screen.client_token = None;
                                state.cross_screen.rx_buf.clear();
                                state.cross_screen_release_holds_and_deactivate(None);
                                return Ok(PostAction::Remove);
                            }
                            let mut processed_this_chunk = 0usize;
                            while let Some(nl_pos) =
                                state.cross_screen.rx_buf.iter().position(|&b| b == b'\n')
                            {
                                processed_this_chunk += 1;
                                let line_bytes: Vec<u8> =
                                    state.cross_screen.rx_buf.drain(..=nl_pos).collect();
                                if line_bytes.len() > MAX_LINE_BYTES {
                                    state.cross_screen.client_token = None;
                                    state.cross_screen.rx_buf.clear();
                                    state.cross_screen_release_holds_and_deactivate(None);
                                    return Ok(PostAction::Remove);
                                }
                                let resp =
                                    match serde_json::from_slice::<CompositorIpcRequest>(&line_bytes)
                                    {
                                        Ok(req) => state.handle_cross_screen_ipc(req),
                                        Err(err) => CompositorIpcResponse::Error {
                                            message: format!("invalid JSON request: {err}"),
                                        },
                                    };
                                if let Ok(mut out) = serde_json::to_vec(&resp) {
                                    out.push(b'\n');
                                    if write_all_nonblocking_with_poll(sock, &out).is_err() {
                                        state.cross_screen.client_token = None;
                                        state.cross_screen.rx_buf.clear();
                                        state.cross_screen_release_holds_and_deactivate(None);
                                        return Ok(PostAction::Remove);
                                    }
                                }
                                if processed_this_chunk >= 64 {
                                    return Ok(PostAction::Continue);
                                }
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            state.cross_screen.client_token = None;
                            state.cross_screen.rx_buf.clear();
                            state.cross_screen_release_holds_and_deactivate(None);
                            return Ok(PostAction::Remove);
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        ) {
            Ok(tok) => self.cross_screen.client_token = Some(tok),
            Err(err) => {
                tracing::warn!("cross-screen: failed to register client source: {}", err.error)
            }
        }
    }

    pub(crate) fn cross_screen_preempt(&mut self, reason: RevokeReason) {
        let video_stop = match reason {
            RevokeReason::ScreenLocked => Some(VideoStopCode::ScreenLocked),
            RevokeReason::AuthDialog => Some(VideoStopCode::AuthDialog),
            RevokeReason::Sleep => Some(VideoStopCode::Sleep),
            _ => None,
        };
        if let Some(code) = video_stop {
            self.cross_screen_stop_video_stream(Some(code));
        }

        if self.cross_screen.active || self.cross_screen.has_remote_holds() {
            self.cross_screen_release_holds_and_deactivate(Some(reason));
        }
    }

    fn arm_cross_screen_lease_timer(&mut self, lease_ms: u64) -> bool {
        let clamped_ms = lease_ms.clamp(150, 5_000);
        let dur = Duration::from_millis(clamped_ms);
        let deadline = Instant::now() + dur;
        self.cross_screen.lease_deadline = Some(deadline);
        if !self.cross_screen.active {
            self.cross_screen.invalidate_lease();
            return false;
        }
        // Keep the existing calloop timer whenever its next wake-up is at or before the new
        // deadline; the callback reads `lease_deadline` and extends itself with `ToInstant`,
        // avoiding timer remove/re-insert churn on every 100ms RenewLease heartbeat.
        if should_reuse_lease_timer(self.cross_screen.lease_timer_wakeup, deadline) {
            return true;
        }
        let generation = self.cross_screen.next_lease_timer(deadline);
        match self
            .loop_handle
            .insert_source(Timer::from_deadline(deadline), move |_, _, state| {
                if !state.cross_screen.current_lease_timer(generation) {
                    return TimeoutAction::Drop;
                }
                let now = Instant::now();
                if let Some(deadline) = state.cross_screen.lease_deadline {
                    if now < deadline {
                        state.cross_screen.lease_timer_wakeup = Some(deadline);
                        return TimeoutAction::ToInstant(deadline);
                    }
                }
                state.cross_screen.lease_timer_wakeup = None;
                state.cross_screen_preempt(RevokeReason::LeaseExpired);
                TimeoutAction::Drop
            }) {
            Ok(_) => true,
            Err(err) => {
                self.cross_screen.lease_timer_wakeup = None;
                tracing::warn!("cross-screen: failed to schedule deadman timer: {}", err.error);
                self.cross_screen_release_holds_and_deactivate(Some(RevokeReason::LeaseExpired));
                false
            }
        }
    }

    pub(crate) fn cross_screen_release_remote_holds_only(&mut self) {
        if !self.cross_screen.has_remote_holds() {
            return;
        }
        self.shift_tap.cancel();
        self.note_press_cancelled();
        let left_button = 0x110; // linux/input-event-codes.h: BTN_LEFT
        let screenshot_drag = std::mem::take(&mut self.cross_screen.remote_screenshot_drag);
        if (screenshot_drag || self.cross_screen.remote_held_buttons.contains(&left_button))
            && !self.agent_guard.human.has_button(left_button)
        {
            self.cancel_zone_drag();
            self.cancel_remote_screenshot_drag();
        }
        let time = self.start_time.elapsed().as_millis() as u32;
        if !self.cross_screen.remote_held_xkb_keys.is_empty() {
            self.stop_key_repeat();
        }
        let keys: Vec<u32> = std::mem::take(&mut self.cross_screen.remote_held_xkb_keys)
            .into_iter()
            .collect();
        for raw_xkb in keys {
            if !self.agent_guard.human.has_key(raw_xkb) {
                self.inject_remote_xkb_key(Keycode::new(raw_xkb), false, time);
            }
        }
        let buttons: Vec<u32> = std::mem::take(&mut self.cross_screen.remote_held_buttons)
            .into_iter()
            .collect();
        let scroll_target = self.cross_screen.remote_scroll_target.take();
        if let Some(pointer) = self.seat.get_pointer() {
            for btn in buttons {
                if !self.agent_guard.human.has_button(btn) {
                    let serial = SERIAL_COUNTER.next_serial();
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button: btn,
                            state: ButtonState::Released,
                            serial,
                            time,
                        },
                    );
                }
            }
            if scroll_target.is_some() && scroll_target == pointer.current_focus() {
                let frame = AxisFrame::new(time)
                    .source(AxisSource::Finger)
                    .stop(Axis::Horizontal)
                    .stop(Axis::Vertical);
                pointer.axis(self, frame);
            }
            pointer.frame(self);
        }
    }

    fn cross_screen_release_holds_and_deactivate(&mut self, latch_reason: Option<RevokeReason>) {
        self.cross_screen.invalidate_lease();
        if let Some(reason) = latch_reason {
            self.cross_screen.latched_revoke_reason = Some(reason);
        }

        self.cross_screen_release_remote_holds_only();

        if self.cross_screen.active {
            self.shift_tap.cancel();
        }
        self.cross_screen.active = false;
        if self.input_devices.set_remote_pointer_active(false) {
            self.queue_input_mode();
            self.queue_redraw_all();
        }
    }

    fn cross_screen_snapshot_dto(&self) -> CompositorIpcStateDto {
        let (w, h) = self
            .space
            .outputs()
            .next()
            .and_then(|o| self.space.output_geometry(o))
            .map(|geo| (geo.size.w, geo.size.h))
            .unwrap_or((1472, 920));
        let pos = self
            .seat
            .get_pointer()
            .map(|p| p.current_location())
            .unwrap_or_default();

        CompositorIpcStateDto {
            output_width: w,
            output_height: h,
            portrait: h > w,
            pointer_x: pos.x,
            pointer_y: pos.y,
            screen_locked: self.session_lock.is_locked() || self.cross_screen.is_greeter,
            auth_dialog_open: self.auth_dialog_open(),
            touch_active: self.touch.fingers_down(),
            pointer_grabbed_by_local: self.agent_guard.human.has_any_button(),
            remote_active: self.cross_screen.active,
            latched_revoke_reason: self.cross_screen.latched_revoke_reason,
            active_file_dnd: !self.session_lock.is_locked()
                && !self.cross_screen.is_greeter
                && !self.auth_dialog_open()
                && self.active_file_dnd,
        }
    }

    fn note_cross_screen_input_activity(&mut self) -> bool {
        let was_blanked = self.idle.blanked;
        if !self.idle.sleeping {
            self.idle_wake();
        }
        was_blanked
    }

    fn ensure_greeter_or_lock_keyboard_focus(
        &mut self,
        pos: Point<f64, smithay::utils::Logical>,
    ) {
        if self.session_lock.is_locked() {
            self.focus_lock_surface_at(pos);
            return;
        }
        if self.cross_screen.is_greeter
            && self
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_none()
        {
            let target = self
                .space
                .element_under(pos)
                .map(|(w, _)| w.clone())
                .or_else(|| self.space.elements().last().cloned());
            if let Some(window) = target {
                self.focus_window(&window, SERIAL_COUNTER.next_serial());
            }
        }
    }

    fn check_enter_guard(&self) -> Option<EnterRejectReason> {
        if self.idle.sleeping {
            return Some(EnterRejectReason::ScreenLocked);
        }
        if self.touch.fingers_down() {
            return Some(EnterRejectReason::TouchActive);
        }
        if self.agent_guard.human.has_any_button() {
            return Some(EnterRejectReason::Busy);
        }
        None
    }

    fn check_protected_guard_before_inject(
        &mut self,
        require_active_lease: bool,
    ) -> Option<RevokeReason> {
        if self.idle.sleeping {
            self.cross_screen_preempt(RevokeReason::Sleep);
            return Some(RevokeReason::Sleep);
        }
        if self.touch.fingers_down() {
            self.cross_screen_preempt(RevokeReason::TouchOverride);
            return Some(RevokeReason::TouchOverride);
        }
        if require_active_lease {
            if !self.cross_screen.active {
                return Some(
                    self.cross_screen
                        .latched_revoke_reason
                        .unwrap_or(RevokeReason::LeaseExpired),
                );
            }
            let now = Instant::now();
            if self.cross_screen.lease_deadline.is_none_or(|d| now >= d) {
                self.cross_screen_preempt(RevokeReason::LeaseExpired);
                return Some(RevokeReason::LeaseExpired);
            }
        }
        None
    }

    fn handle_cross_screen_ipc(&mut self, req: CompositorIpcRequest) -> CompositorIpcResponse {
        match req {
            CompositorIpcRequest::Snapshot => CompositorIpcResponse::Snapshot {
                state: self.cross_screen_snapshot_dto(),
            },
            CompositorIpcRequest::EnterSession { x, y, lease_ms } => {
                if let Some(reason) = self.check_enter_guard() {
                    self.cross_screen_release_holds_and_deactivate(None);
                    return CompositorIpcResponse::Entered {
                        ok: false,
                        x,
                        y,
                        reject_reason: Some(reason),
                    };
                }
                let _ = self.note_cross_screen_input_activity();
                self.cross_screen.latched_revoke_reason = None;
                if !self.cross_screen.active {
                    self.shift_tap.cancel();
                }
                self.cross_screen.active = true;
                if self.input_devices.set_remote_pointer_active(true) {
                    self.queue_input_mode();
                    self.queue_redraw_all();
                }
                if !self.arm_cross_screen_lease_timer(lease_ms) {
                    return CompositorIpcResponse::Entered {
                        ok: false,
                        x,
                        y,
                        reject_reason: Some(EnterRejectReason::Busy),
                    };
                }

                let from = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or_default();
                let clamped = self.clamp_to_outputs(from, Point::from((x, y)));
                let time = self.start_time.elapsed().as_millis() as u32;
                self.agent_guard.human.pointer(Instant::now());
                self.touch.pointer_moved();
                self.pointer_moved(clamped, time);
                let actual = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or(clamped);
                self.ensure_greeter_or_lock_keyboard_focus(actual);
                CompositorIpcResponse::Entered {
                    ok: true,
                    x: actual.x,
                    y: actual.y,
                    reject_reason: None,
                }
            }
            CompositorIpcRequest::RenewLease { lease_ms } => {
                if self.check_protected_guard_before_inject(true).is_none() {
                    let _ = self.arm_cross_screen_lease_timer(lease_ms);
                }
                CompositorIpcResponse::Snapshot {
                    state: self.cross_screen_snapshot_dto(),
                }
            }
            CompositorIpcRequest::SetActive { active, lease_ms } => {
                if active {
                    if self.check_enter_guard().is_some() {
                        self.cross_screen_release_holds_and_deactivate(None);
                        return CompositorIpcResponse::Ok;
                    }
                    let _ = self.note_cross_screen_input_activity();
                    self.cross_screen.latched_revoke_reason = None;
                    if !self.cross_screen.active {
                        self.shift_tap.cancel();
                    }
                    self.cross_screen.active = true;
                    if self.input_devices.set_remote_pointer_active(true) {
                        self.queue_input_mode();
                        self.queue_redraw_all();
                    }
                    if self.arm_cross_screen_lease_timer(lease_ms) {
                        let cur = self
                            .seat
                            .get_pointer()
                            .map(|p| p.current_location())
                            .unwrap_or_default();
                        self.ensure_greeter_or_lock_keyboard_focus(cur);
                    }
                } else {
                    self.cross_screen_release_holds_and_deactivate(None);
                }
                CompositorIpcResponse::Ok
            }
            CompositorIpcRequest::Warp { x, y } => {
                if self.check_protected_guard_before_inject(true).is_some() {
                    return CompositorIpcResponse::Warped { x, y };
                }
                let _ = self.note_cross_screen_input_activity();
                self.agent_guard.human.pointer(Instant::now());
                let from = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or_default();
                let clamped = self.clamp_to_outputs(from, Point::from((x, y)));
                let time = self.start_time.elapsed().as_millis() as u32;
                self.touch.pointer_moved();
                self.pointer_moved(clamped, time);
                CompositorIpcResponse::Warped {
                    x: clamped.x,
                    y: clamped.y,
                }
            }
            CompositorIpcRequest::MoveAbs { x, y } => {
                let (out_w, out_h) = self
                    .space
                    .outputs()
                    .next()
                    .and_then(|o| self.space.output_geometry(o))
                    .map(|g| (g.size.w, g.size.h))
                    .unwrap_or((1472, 920));
                if let Some(reason) = self.check_protected_guard_before_inject(true) {
                    let cur = self
                        .seat
                        .get_pointer()
                        .map(|p| p.current_location())
                        .unwrap_or_default();
                    return CompositorIpcResponse::Moved {
                        final_x: cur.x,
                        final_y: cur.y,
                        residual_dx: 0.0,
                        residual_dy: 0.0,
                        output_width: out_w,
                        output_height: out_h,
                        applied: false,
                        revoked_reason: Some(reason),
                    };
                }
                let _ = self.note_cross_screen_input_activity();
                self.agent_guard.human.pointer(Instant::now());
                let from = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or_default();
                let clamped = self.clamp_to_outputs(from, Point::from((x, y)));
                let time = self.start_time.elapsed().as_millis() as u32;
                self.touch.pointer_moved();
                self.pointer_moved(clamped, time);
                let actual = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or(clamped);
                CompositorIpcResponse::Moved {
                    final_x: actual.x,
                    final_y: actual.y,
                    residual_dx: 0.0,
                    residual_dy: 0.0,
                    output_width: out_w,
                    output_height: out_h,
                    applied: true,
                    revoked_reason: None,
                }
            }
            CompositorIpcRequest::MoveRel { dx, dy } => {
                let (out_w, out_h) = self
                    .space
                    .outputs()
                    .next()
                    .and_then(|o| self.space.output_geometry(o))
                    .map(|g| (g.size.w, g.size.h))
                    .unwrap_or((1472, 920));
                if let Some(reason) = self.check_protected_guard_before_inject(true) {
                    let cur = self
                        .seat
                        .get_pointer()
                        .map(|p| p.current_location())
                        .unwrap_or_default();
                    return CompositorIpcResponse::Moved {
                        final_x: cur.x,
                        final_y: cur.y,
                        residual_dx: 0.0,
                        residual_dy: 0.0,
                        output_width: out_w,
                        output_height: out_h,
                        applied: false,
                        revoked_reason: Some(reason),
                    };
                }
                let _ = self.note_cross_screen_input_activity();
                self.agent_guard.human.pointer(Instant::now());
                let from = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or_default();
                let target = Point::from((from.x + dx, from.y + dy));
                let clamped = self.clamp_to_outputs(from, target);
                let time = self.start_time.elapsed().as_millis() as u32;
                self.touch.pointer_moved();
                self.pointer_moved(clamped, time);
                let actual = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or(clamped);
                CompositorIpcResponse::Moved {
                    final_x: actual.x,
                    final_y: actual.y,
                    residual_dx: target.x - actual.x,
                    residual_dy: target.y - actual.y,
                    output_width: out_w,
                    output_height: out_h,
                    applied: true,
                    revoked_reason: None,
                }
            }
            CompositorIpcRequest::Button { button, pressed } => {
                if let Some(reason) = self.check_protected_guard_before_inject(true) {
                    return CompositorIpcResponse::Applied {
                        applied: false,
                        revoked_reason: Some(reason),
                    };
                }
                let was_blanked = self.note_cross_screen_input_activity();
                self.agent_guard.human.pointer(Instant::now());
                if was_blanked && pressed {
                    return CompositorIpcResponse::Applied {
                        applied: true,
                        revoked_reason: None,
                    };
                }
                let time = self.start_time.elapsed().as_millis() as u32;
                let code = button.evdev_code();
                if pressed {
                    self.pointer_reenters(time);
                    let loc = self
                        .seat
                        .get_pointer()
                        .map(|p| p.current_location())
                        .unwrap_or_default();
                    self.ensure_greeter_or_lock_keyboard_focus(loc);
                } else if code == 0x110 && std::mem::take(&mut self.cross_screen.remote_screenshot_drag)
                {
                    let _ = self.screenshot_button(code, ButtonState::Released);
                    return CompositorIpcResponse::Applied {
                        applied: true,
                        revoked_reason: None,
                    };
                }
                let was_remote = self.cross_screen.remote_held_buttons.contains(&code);
                let held_by_human = self.agent_guard.human.has_button(code);
                if pressed {
                    if should_forward_union_transition(true, was_remote, held_by_human) {
                        if self.press_button(code, ButtonState::Pressed, time).is_some() {
                            self.cross_screen.remote_held_buttons.insert(code);
                        } else if code == 0x110 && self.screenshot_area.is_some() {
                            self.cross_screen.remote_screenshot_drag = true;
                        }
                    } else if was_remote || held_by_human {
                        self.cross_screen.remote_held_buttons.insert(code);
                    }
                } else {
                    self.cross_screen.remote_held_buttons.remove(&code);
                    if should_forward_union_transition(false, was_remote, held_by_human) {
                        self.pointer_reenters(time);
                        let _ = self.press_button(code, ButtonState::Released, time);
                    }
                }
                CompositorIpcResponse::Applied {
                    applied: true,
                    revoked_reason: None,
                }
            }
            CompositorIpcRequest::Scroll { dx, dy, is_stop } => {
                if let Some(reason) = self.check_protected_guard_before_inject(true) {
                    return CompositorIpcResponse::Applied {
                        applied: false,
                        revoked_reason: Some(reason),
                    };
                }
                let _ = self.note_cross_screen_input_activity();
                self.agent_guard.human.pointer(Instant::now());
                let time = self.start_time.elapsed().as_millis() as u32;
                self.pointer_reenters(time);
                let Some(pointer) = self.seat.get_pointer() else {
                    return CompositorIpcResponse::Applied {
                        applied: false,
                        revoked_reason: None,
                    };
                };
                let target = pointer.current_focus();
                // A delayed stop belongs to the old surface. Do not fling the
                // window the pointer entered after the last scroll sample.
                if is_stop
                    && dx == 0.0
                    && dy == 0.0
                    && self.cross_screen.remote_scroll_target.take() != target
                {
                    return CompositorIpcResponse::Applied {
                        applied: true,
                        revoked_reason: None,
                    };
                }
                let speed = self.pointer_prefs().scroll_speed
                    * target.as_ref().map_or(1.0, |surface| {
                        let root = self.root_surface(surface);
                        with_states(&root, |states| {
                            let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
                                return 1.0;
                            };
                            self.config
                                .input
                                .cross_screen_scroll_factor(data.lock().unwrap().app_id.as_deref())
                        })
                    });
                let mut frame = AxisFrame::new(time).source(AxisSource::Finger);
                if dx != 0.0 {
                    frame = frame.value(Axis::Horizontal, dx * speed);
                }
                if dy != 0.0 {
                    frame = frame.value(Axis::Vertical, dy * speed);
                }
                if is_stop {
                    frame = frame.stop(Axis::Horizontal).stop(Axis::Vertical);
                    self.cross_screen.remote_scroll_target = None;
                } else if dx != 0.0 || dy != 0.0 {
                    self.shift_tap.cancel();
                    self.cross_screen.remote_scroll_target = target;
                }
                pointer.axis(self, frame);
                pointer.frame(self);
                CompositorIpcResponse::Applied {
                    applied: true,
                    revoked_reason: None,
                }
            }
            CompositorIpcRequest::Key {
                evdev_code,
                pressed,
            } => {
                if let Some(reason) = self.check_protected_guard_before_inject(true) {
                    return CompositorIpcResponse::Applied {
                        applied: false,
                        revoked_reason: Some(reason),
                    };
                }
                let was_blanked = self.note_cross_screen_input_activity();
                if was_blanked && pressed {
                    return CompositorIpcResponse::Applied {
                        applied: true,
                        revoked_reason: None,
                    };
                }
                if pressed {
                    let loc = self
                        .seat
                        .get_pointer()
                        .map(|p| p.current_location())
                        .unwrap_or_default();
                    self.ensure_greeter_or_lock_keyboard_focus(loc);
                }
                let raw_xkb = evdev_code.saturating_add(EVDEV_OFFSET);
                let was_remote = self.cross_screen.remote_held_xkb_keys.contains(&raw_xkb);
                let held_by_human = self.agent_guard.human.has_key(raw_xkb);
                if pressed {
                    if !was_remote {
                        self.shift_tap.cancel();
                    }
                    self.cross_screen.remote_held_xkb_keys.insert(raw_xkb);
                } else {
                    self.cross_screen.remote_held_xkb_keys.remove(&raw_xkb);
                }
                if should_forward_union_transition(pressed, was_remote, held_by_human) {
                    let time = self.start_time.elapsed().as_millis() as u32;
                    self.inject_remote_xkb_key(Keycode::new(raw_xkb), pressed, time);
                }
                CompositorIpcResponse::Applied {
                    applied: true,
                    revoked_reason: None,
                }
            }
            CompositorIpcRequest::Revoke => {
                self.cross_screen_release_holds_and_deactivate(None);
                CompositorIpcResponse::Ok
            }
        }
    }
}

fn write_immediate_video_stop(mut sock: UnixStream, code: VideoStopCode) -> std::io::Result<()> {
    let hdr = encode_bcsv_header(
        BCSV_KIND_STOPPED,
        code as u8,
        false,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    );
    sock.write_all(&hdr)?;
    sock.flush()
}

fn write_all_nonblocking_with_poll(sock: &mut UnixStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        match sock.write(data) {
            Ok(0) => return Err(std::io::Error::new(ErrorKind::WriteZero, "write zero")),
            Ok(n) => data = &data[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: sock.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&raw mut pfd, 1, 50) };
                if rc <= 0 {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    sock.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn verify_same_uid_peer_accepts_own_uid_socketpair() {
        let (a, b) = UnixStream::pair().expect("socketpair");
        assert!(verify_same_uid_peer(&a));
        assert!(verify_same_uid_peer(&b));
        assert!(verify_control_peer(&a, false));
        assert!(verify_control_peer(&b, true));
    }

    #[test]
    fn greeter_peer_group_gate_rejects_root_system_and_non_members() {
        assert!(!is_authorized_greeter_peer_kernel_groups(0, 990, &[990], 990));
        assert!(!is_authorized_greeter_peer_kernel_groups(996, 990, &[990], 990));
        assert!(!is_authorized_greeter_peer_kernel_groups(65_534, 990, &[990], 990));
        assert!(!is_authorized_greeter_peer_kernel_groups(1000, 1000, &[27, 44], 990));
        assert!(is_authorized_greeter_peer_kernel_groups(1000, 990, &[], 990));
        assert!(is_authorized_greeter_peer_kernel_groups(1000, 1000, &[27, 990], 990));

        let (a, b) = UnixStream::pair().expect("socketpair");
        assert!(read_peer_supplementary_groups(&a).is_some());
        drop(b);

        let tmp = std::env::temp_dir().join(format!(
            "bunt_cs_sock_perm_test_{}.sock",
            std::process::id()
        ));
        let listener = bind_restricted_unix_listener(&tmp, false).expect("bind 0600");
        let mode = fs::symlink_metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(listener);
        let _ = fs::remove_file(&tmp);

        let non_sock = std::env::temp_dir().join(format!(
            "bunt_cs_non_sock_test_{}.tmp",
            std::process::id()
        ));
        fs::write(&non_sock, b"keep").unwrap();
        assert!(bind_restricted_unix_listener(&non_sock, false).is_err());
        assert_eq!(fs::read(&non_sock).unwrap(), b"keep");
        let _ = fs::remove_file(&non_sock);
    }

    #[test]
    fn ipc_json_roundtrip_matches_daemon_schema() {
        let req = CompositorIpcRequest::MoveAbs { x: 736.0, y: 460.0 };
        let line = serde_json::to_string(&req).unwrap();
        assert_eq!(line, r#"{"op":"move_abs","x":736.0,"y":460.0}"#);
        let parsed: CompositorIpcRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, req);

        let vcmd = CompositorVideoIpcCommand::StartStream {
            max_edge: 1152,
            fps: 30,
        };
        let vline = serde_json::to_string(&vcmd).unwrap();
        assert_eq!(vline, r#"{"op":"start_stream","max_edge":1152,"fps":30}"#);
    }

    #[test]
    fn bcsv_header_and_even_video_dimensions_match_protocol() {
        assert_eq!(compute_even_video_dimensions(2944, 1840, 1152), (1152, 720));
        assert_eq!(compute_even_video_dimensions(1840, 2944, 1152), (720, 1152));
        let hdr = encode_bcsv_header(
            BCSV_KIND_RGBA_FRAME,
            0,
            false,
            7,
            1234,
            1152,
            720,
            1472,
            920,
            2,
            1152 * 720 * 4,
        );
        assert_eq!(&hdr[0..4], b"BCSV");
        assert_eq!(hdr[4], 1);
        assert_eq!(u16::from_be_bytes([hdr[24], hdr[25]]), 1152);
        assert_eq!(u16::from_be_bytes([hdr[26], hdr[27]]), 720);
    }

    #[test]
    fn union_hold_transition_prevents_premature_release_when_physical_and_remote_overlap() {
        assert!(should_forward_union_transition(true, false, false));
        assert!(!should_forward_union_transition(true, false, true));
        assert!(!should_forward_union_transition(false, true, true));
        assert!(should_forward_union_transition(false, true, false));
    }

    #[test]
    fn readable_revoke_and_ready_expiry_can_share_a_dispatch_batch() {
        use smithay::reexports::calloop::{EventLoop, ping::make_ping};

        let mut events = EventLoop::<(CrossScreenState, usize)>::try_new().unwrap();
        let (ping, source) = make_ping().unwrap();
        let mut state = (CrossScreenState::default(), 0);
        let now = Instant::now();
        let old = state.0.next_lease_timer(now);
        let handle = events.handle();
        handle.insert_source(source, move |(), _, state| {
            state.0.invalidate_lease();
            state.0.next_lease_timer(now + Duration::from_secs(1));
        }).unwrap();
        handle.insert_source(Timer::from_deadline(now), move |_, _, state| {
            assert!(!state.0.current_lease_timer(old));
            state.1 += 1;
            TimeoutAction::Drop
        }).unwrap();
        ping.ping();
        events.dispatch(Duration::from_millis(50), &mut state).unwrap();
        assert_eq!(state.1, 1);
        assert_eq!(state.0.lease_timer_wakeup, Some(now + Duration::from_secs(1)));
    }

    #[test]
    fn revoke_and_immediate_reentry_disarm_the_already_queued_expiry() {
        let mut state = CrossScreenState::default();
        let now = Instant::now();
        let old = state.next_lease_timer(now);
        state.invalidate_lease();
        assert!(!state.current_lease_timer(old));
        let new = state.next_lease_timer(now);
        assert!(!state.current_lease_timer(old));
        assert!(state.current_lease_timer(new));
        let earlier = state.next_lease_timer(now - Duration::from_millis(1));
        assert!(!state.current_lease_timer(new));
        assert!(state.current_lease_timer(earlier));
    }

    #[test]
    fn lease_timer_is_reused_when_heartbeat_extends_deadline() {
        let base = Instant::now();
        let initial_wakeup = base + Duration::from_millis(500);
        assert!(!should_reuse_lease_timer(None, initial_wakeup));
        for step in 1..=20 {
            let extended = initial_wakeup + Duration::from_millis(step * 100);
            assert!(should_reuse_lease_timer(Some(initial_wakeup), extended));
        }
        let shorter = base + Duration::from_millis(200);
        assert!(!should_reuse_lease_timer(Some(initial_wakeup), shorter));
    }
}
