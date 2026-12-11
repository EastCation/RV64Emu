use std::collections::VecDeque;
use std::ffi::{c_char, c_void};
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::Instant;

use libloading::os::windows::Library;
use windows_sys::Win32::Networking::WinSock::{
    IN6_ADDR, POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET, WSAPOLLFD, WSAPoll,
};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

const POLL_IN: i32 = 1;
const POLL_OUT: i32 = 2;
const POLL_ERR: i32 = 8;
const POLL_HUP: i32 = 16;
const MAX_FRAMES: usize = 256;
pub(super) const MAX_FRAME_SIZE: usize = 1518;

/// Directory name under `%LOCALAPPDATA%\MoeRain RV64 Emu\slirp`; bump when the
/// bundled libraries change so an already loaded DLL is never replaced.
const BUNDLE_VERSION: &str = "libslirp-4.9-glib-2.88";
const BUNDLED: [(&str, &[u8]); 5] = [
    ("libslirp-0.dll", include_bytes!("../../assets/slirp/libslirp-0.dll")),
    (
        "libglib-2.0-0.dll",
        include_bytes!("../../assets/slirp/libglib-2.0-0.dll"),
    ),
    (
        "libintl-8.dll",
        include_bytes!("../../assets/slirp/libintl-8.dll"),
    ),
    (
        "libiconv-2.dll",
        include_bytes!("../../assets/slirp/libiconv-2.dll"),
    ),
    (
        "libpcre2-8-0.dll",
        include_bytes!("../../assets/slirp/libpcre2-8-0.dll"),
    ),
];

/// Find a libslirp DLL. An explicit `MOERAIN_SLIRP_DLL` or a DLL beside the
/// executable wins; otherwise the copies embedded in this binary are unpacked
/// to the per-user cache and used, so no external QEMU installation is needed.
pub(super) fn backend_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("MOERAIN_SLIRP_DLL") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "MOERAIN_SLIRP_DLL points at {}, which is not a file",
                path.display()
            ),
        ));
    }
    if let Some(directory) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        for candidate in [
            directory.join("libslirp-0.dll"),
            directory.join("slirp").join("libslirp-0.dll"),
        ] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    extract_bundled()
}

fn extract_bundled() -> io::Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(std::env::temp_dir)
        .join("MoeRain RV64 Emu")
        .join("slirp")
        .join(BUNDLE_VERSION);
    std::fs::create_dir_all(&root)?;
    for (name, bytes) in BUNDLED {
        let path = root.join(name);
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() == bytes.len() as u64) {
            continue;
        }
        let temporary = root.join(format!(".{name}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, bytes)?;
        if let Err(error) = std::fs::rename(&temporary, &path) {
            // Another emulator instance may have the DLL loaded. Reuse it when
            // it is the expected build; otherwise surface the install error.
            let _ = std::fs::remove_file(&temporary);
            if !std::fs::metadata(&path).is_ok_and(|meta| meta.len() == bytes.len() as u64) {
                return Err(error);
            }
        }
    }
    Ok(root.join("libslirp-0.dll"))
}

// libslirp 4.9's SlirpConfig and SlirpCb. Version 6 uses full-width Winsock handles.
#[repr(C)]
struct SlirpConfig {
    version: u32,
    restricted: i32,
    in_enabled: bool,
    vnetwork: u32,
    vnetmask: u32,
    vhost: u32,
    in6_enabled: bool,
    vprefix_addr6: IN6_ADDR,
    vprefix_len: u8,
    vhost6: IN6_ADDR,
    vhostname: *const c_char,
    tftp_server_name: *const c_char,
    tftp_path: *const c_char,
    bootfile: *const c_char,
    vdhcp_start: u32,
    vnameserver: u32,
    vnameserver6: IN6_ADDR,
    vdnssearch: *const *const c_char,
    vdomainname: *const c_char,
    if_mtu: usize,
    if_mru: usize,
    disable_host_loopback: bool,
    enable_emu: bool,
    outbound_addr: *const c_void,
    outbound_addr6: *const c_void,
    disable_dns: bool,
    disable_dhcp: bool,
    mfr_id: u32,
    oob_eth_addr: [u8; 6],
}

type Wake = unsafe extern "C" fn(*mut c_void);
type SocketCallback = unsafe extern "C" fn(SOCKET, *mut c_void);
type TimerNew = unsafe extern "C" fn(Wake, *mut c_void, *mut c_void) -> *mut c_void;
type TimerNewOpaque = unsafe extern "C" fn(i32, *mut c_void, *mut c_void) -> *mut c_void;
type PollAdd = unsafe extern "C" fn(SOCKET, i32, *mut c_void) -> i32;
type PollEvents = unsafe extern "C" fn(i32, *mut c_void) -> i32;

#[repr(C)]
struct Callbacks {
    send_packet: unsafe extern "C" fn(*const u8, usize, *mut c_void) -> isize,
    guest_error: unsafe extern "C" fn(*const c_char, *mut c_void),
    clock_get_ns: unsafe extern "C" fn(*mut c_void) -> i64,
    timer_new: Option<TimerNew>,
    timer_free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    timer_mod: Option<unsafe extern "C" fn(*mut c_void, i64, *mut c_void)>,
    register_poll_fd: Option<unsafe extern "C" fn(i32, *mut c_void)>,
    unregister_poll_fd: Option<unsafe extern "C" fn(i32, *mut c_void)>,
    notify: Wake,
    init_completed: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    timer_new_opaque: Option<TimerNewOpaque>,
    register_poll_socket: SocketCallback,
    unregister_poll_socket: SocketCallback,
}

static CALLBACKS: Callbacks = Callbacks {
    send_packet,
    guest_error: ignore_guest_error,
    clock_get_ns,
    // libslirp only creates a timer for router advertisements. This backend is IPv4-only.
    timer_new: None,
    timer_free: None,
    timer_mod: None,
    register_poll_fd: None,
    unregister_poll_fd: None,
    notify: ignore_notify,
    init_completed: None,
    timer_new_opaque: None,
    register_poll_socket: ignore_socket,
    unregister_poll_socket: ignore_socket,
};

struct CallbackState {
    start: Instant,
    frames: VecDeque<Vec<u8>>,
}

pub(super) struct Slirp {
    context: NonNull<c_void>,
    cleanup: unsafe extern "C" fn(*mut c_void),
    input: unsafe extern "C" fn(*mut c_void, *const u8, i32),
    poll_fill: unsafe extern "C" fn(*mut c_void, *mut u32, PollAdd, *mut c_void),
    poll_events: unsafe extern "C" fn(*mut c_void, i32, PollEvents, *mut c_void),
    state: Box<CallbackState>,
    sockets: Vec<WSAPOLLFD>,
    _library: Library,
}

impl Slirp {
    pub(super) fn open_auto() -> io::Result<Self> {
        let path = backend_path()?;
        // The extraction cache path is stable; keep errors tied to the DLL.
        Self::open(&path)
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
    }

    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        // The caller selects an installed DLL; keep it loaded until slirp_cleanup runs.
        let library = unsafe {
            Library::load_with_flags(
                &path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(io::Error::other)?;
        let load_error =
            |error| io::Error::other(format!("libslirp 4.9 or newer is required: {error}"));
        type New =
            unsafe extern "C" fn(*const SlirpConfig, *const Callbacks, *mut c_void) -> *mut c_void;
        // The export signatures and versioned layouts are from libslirp.h.
        let (new, cleanup, input, poll_fill, poll_events) = unsafe {
            (
                *library.get::<New>(b"slirp_new\0").map_err(load_error)?,
                *library.get(b"slirp_cleanup\0").map_err(load_error)?,
                *library.get(b"slirp_input\0").map_err(load_error)?,
                *library
                    .get(b"slirp_pollfds_fill_socket\0")
                    .map_err(load_error)?,
                *library.get(b"slirp_pollfds_poll\0").map_err(load_error)?,
            )
        };
        // All-zero is valid for the integer, boolean, pointer and address fields.
        let mut config: SlirpConfig = unsafe { std::mem::zeroed() };
        config.version = 6;
        config.in_enabled = true;
        config.vnetwork = u32::from_ne_bytes([10, 0, 2, 0]);
        config.vnetmask = u32::from_ne_bytes([255, 255, 255, 0]);
        config.vhost = u32::from_ne_bytes([10, 0, 2, 2]);
        config.vdhcp_start = u32::from_ne_bytes([10, 0, 2, 15]);
        config.vnameserver = u32::from_ne_bytes([10, 0, 2, 3]);
        config.disable_host_loopback = true;
        let mut state = Box::new(CallbackState {
            start: Instant::now(),
            frames: VecDeque::new(),
        });
        // The boxed callback state keeps a fixed address for the lifetime of the context.
        let context = unsafe { new(&config, &CALLBACKS, (&raw mut *state).cast()) };
        let context = NonNull::new(context)
            .ok_or_else(|| io::Error::other("libslirp initialization failed"))?;
        Ok(Self {
            context,
            cleanup,
            input,
            poll_fill,
            poll_events,
            state,
            sockets: Vec::new(),
            _library: library,
        })
    }

    pub(super) fn frames(&mut self) -> &mut VecDeque<Vec<u8>> {
        &mut self.state.frames
    }

    pub(super) fn transmit(&mut self, frame: &[u8]) {
        // libslirp reads the bounded Ethernet frame synchronously.
        unsafe { (self.input)(self.context.as_ptr(), frame.as_ptr(), frame.len() as i32) };
    }

    pub(super) fn poll(&mut self) {
        self.sockets.clear();
        let mut timeout = 0;
        let opaque = (&raw mut self.sockets).cast();
        // Both callbacks run synchronously and borrow the socket list through `opaque`.
        unsafe {
            (self.poll_fill)(self.context.as_ptr(), &mut timeout, add_socket, opaque);
            let error = !self.sockets.is_empty()
                && WSAPoll(self.sockets.as_mut_ptr(), self.sockets.len() as u32, 0) < 0;
            (self.poll_events)(
                self.context.as_ptr(),
                i32::from(error),
                socket_events,
                opaque,
            );
        }
    }
}

impl Drop for Slirp {
    fn drop(&mut self) {
        // The context owns libslirp's sockets. It must be destroyed before the callback state.
        unsafe { (self.cleanup)(self.context.as_ptr()) };
    }
}

unsafe extern "C" fn send_packet(frame: *const u8, len: usize, opaque: *mut c_void) -> isize {
    // libslirp supplies a live buffer and our boxed callback state.
    let state = unsafe { &mut *opaque.cast::<CallbackState>() };
    if (14..=MAX_FRAME_SIZE).contains(&len) && state.frames.len() < MAX_FRAMES {
        let bytes = unsafe { std::slice::from_raw_parts(frame, len) };
        state.frames.push_back(bytes.to_vec());
    }
    len as isize
}

unsafe extern "C" fn clock_get_ns(opaque: *mut c_void) -> i64 {
    let state = unsafe { &*opaque.cast::<CallbackState>() };
    state.start.elapsed().as_nanos().min(i64::MAX as u128) as i64
}

unsafe extern "C" fn ignore_notify(_: *mut c_void) {}

unsafe extern "C" fn ignore_guest_error(_: *const c_char, _: *mut c_void) {}

unsafe extern "C" fn ignore_socket(_: SOCKET, _: *mut c_void) {}

unsafe extern "C" fn add_socket(fd: SOCKET, events: i32, opaque: *mut c_void) -> i32 {
    let sockets = unsafe { &mut *opaque.cast::<Vec<WSAPOLLFD>>() };
    let index = sockets.len() as i32;
    let mut wanted = 0;
    if events & POLL_IN != 0 {
        wanted |= POLLRDNORM;
    }
    if events & POLL_OUT != 0 {
        wanted |= POLLWRNORM;
    }
    sockets.push(WSAPOLLFD {
        fd,
        events: wanted,
        revents: 0,
    });
    index
}

unsafe extern "C" fn socket_events(index: i32, opaque: *mut c_void) -> i32 {
    let sockets = unsafe { &*opaque.cast::<Vec<WSAPOLLFD>>() };
    let Some(socket) = sockets.get(index as usize) else {
        return 0;
    };
    let mut events = 0;
    if socket.revents & POLLRDNORM != 0 {
        events |= POLL_IN;
    }
    if socket.revents & POLLWRNORM != 0 {
        events |= POLL_OUT;
    }
    if socket.revents & (POLLERR | POLLNVAL) != 0 {
        events |= POLL_ERR;
    }
    if socket.revents & POLLHUP != 0 {
        events |= POLL_HUP;
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_backend_answers_arp() {
        let path = backend_path().expect("locate the bundled libslirp");
        assert!(path.is_file(), "{} is missing", path.display());
        let mut slirp = Slirp::open(&path).expect("open libslirp");

        // Ethernet broadcast + ARP request: who has 10.0.2.2, tell 10.0.2.15.
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0xff; 6]);
        frame.extend_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        frame.extend_from_slice(&[0x08, 0x06]);
        frame.extend_from_slice(&[0x00, 0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x01]);
        frame.extend_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        frame.extend_from_slice(&[10, 0, 2, 15]);
        frame.extend_from_slice(&[0; 6]);
        frame.extend_from_slice(&[10, 0, 2, 2]);
        slirp.transmit(&frame);

        for _ in 0..100 {
            slirp.poll();
            if let Some(reply) = slirp.frames().pop_front() {
                assert_eq!(&reply[12..14], &[0x08, 0x06], "expected an ARP reply");
                assert_eq!(&reply[28..32], &[10, 0, 2, 2], "sender is the gateway");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("libslirp did not answer the ARP request");
    }
}
