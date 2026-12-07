//! RAR (v1.5 - v7) extraction through the UnRAR library, streaming file data through
//! the UCM_PROCESSDATA callback so members of any size are never buffered in memory.

use std::{

    io::{self, Write},
    os::raw::{c_int, c_uint},
    path::Path,
    sync::Arc,
};

use unrar_sys as sys;

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    entry::{Entry, EntryKind, Timestamp, normalize_name},
    error::{Error, Result},
    format::Format,
    progress::Progress,
    sink::{EntrySink, Selection},
};

const REDIR_UNIX_SYMLINK: c_uint = 1;
const REDIR_WIN_SYMLINK: c_uint = 2;
const REDIR_JUNCTION: c_uint = 3;
const REDIR_HARDLINK: c_uint = 4;
const HOST_UNIX: c_uint = 3;
const UCM_LARGEDICT: sys::UINT = 5;

/// Correct bindings for the structs in unrar's `dll.hpp`, which is compiled under
/// `#pragma pack(1)`. (unrar_sys 0.5 declares them with natural alignment, which
/// shifts every field after the first pointer and makes unrar write through
/// garbage pointers.)
mod ffi {
    use std::ffi::{c_char, c_int, c_uint, c_void};

    use libc::wchar_t;

    #[repr(C, packed)]
    pub struct OpenArchiveDataEx {
        pub arc_name: *const c_char,
        pub arc_name_w: *const wchar_t,
        pub open_mode: c_uint,
        pub open_result: c_uint,
        pub cmt_buf: *mut c_char,
        pub cmt_buf_size: c_uint,
        pub cmt_size: c_uint,
        pub cmt_state: c_uint,
        pub flags: c_uint,
        pub callback: Option<super::sys::Callback>,
        pub user_data: super::sys::LPARAM,
        pub op_flags: c_uint,
        pub cmt_buf_w: *mut wchar_t,
        pub reserved: [c_uint; 25],
    }

    #[repr(C, packed)]
    pub struct HeaderDataEx {
        pub arc_name: [c_char; 1024],
        pub arc_name_w: [wchar_t; 1024],
        pub file_name: [c_char; 1024],
        pub file_name_w: [wchar_t; 1024],
        pub flags: c_uint,
        pub pack_size: c_uint,
        pub pack_size_high: c_uint,
        pub unp_size: c_uint,
        pub unp_size_high: c_uint,
        pub host_os: c_uint,
        pub file_crc: c_uint,
        pub file_time: c_uint,
        pub unp_ver: c_uint,
        pub method: c_uint,
        pub file_attr: c_uint,
        pub cmt_buf: *mut c_char,
        pub cmt_buf_size: c_uint,
        pub cmt_size: c_uint,
        pub cmt_state: c_uint,
        pub dict_size: c_uint,
        pub hash_type: c_uint,
        pub hash: [c_char; 32],
        pub redir_type: c_uint,
        pub redir_name: *mut wchar_t,
        pub redir_name_size: c_uint,
        pub dir_target: c_uint,
        pub mtime_low: c_uint,
        pub mtime_high: c_uint,
        pub ctime_low: c_uint,
        pub ctime_high: c_uint,
        pub atime_low: c_uint,
        pub atime_high: c_uint,
        pub arc_name_ex: *mut wchar_t,
        pub arc_name_ex_size: c_uint,
        pub file_name_ex: *mut wchar_t,
        pub file_name_ex_size: c_uint,
        pub reserved: [c_uint; 982],
    }

    // Sizes of the packed C definitions (UnRAR 7.x dll.hpp).
    const _: () = assert!(std::mem::size_of::<OpenArchiveDataEx>() == 176);
    const _: () = assert!(std::mem::size_of::<HeaderDataEx>() == 14340);

    unsafe extern "C" {
        #[link_name = "RAROpenArchiveEx"]
        pub fn open_archive_ex(data: *mut OpenArchiveDataEx) -> *mut c_void;
        #[link_name = "RARCloseArchive"]
        pub fn close_archive(h: *mut c_void) -> c_int;
        #[link_name = "RARReadHeaderEx"]
        pub fn read_header_ex(h: *mut c_void, data: *mut HeaderDataEx) -> c_int;
        #[link_name = "RARProcessFileW"]
        pub fn process_file_w(h: *mut c_void, op: c_int, path: *const wchar_t, name: *const wchar_t) -> c_int;
    }
}

fn wide(s: &str) -> Vec<libc::wchar_t> {
    s.chars().map(|c| c as libc::wchar_t).chain(std::iter::once(0)).collect()
}

fn from_wide(w: &[libc::wchar_t]) -> String {
    w.iter()
        .take_while(|&&c| c != 0)
        .filter_map(|&c| char::from_u32(c as u32))
        .collect()
}

/// State shared with the C callback.
struct CbState {
    password: Option<Vec<libc::wchar_t>>,
    password_requested: bool,
    out: Option<*mut dyn Write>,
    write_error: Option<io::Error>,
    progress: Option<Arc<Progress>>,
}

extern "C" fn callback(msg: sys::UINT, user: sys::LPARAM, p1: sys::LPARAM, p2: sys::LPARAM) -> c_int {
    // SAFETY: `user` is the CbState pointer we registered; it outlives the handle.
    let state = unsafe { &mut *(user as *mut CbState) };
    match msg {
        sys::UCM_PROCESSDATA => {
            let data = unsafe { std::slice::from_raw_parts(p1 as *const u8, p2 as usize) };
            if let Some(p) = &state.progress {
                if p.is_cancelled() {
                    return -1;
                }
                if p.is_paused() {
                    let _ = p.io_checkpoint();
                }
                p.add_bytes(data.len() as u64);
            }
            if let Some(out) = state.out {
                // SAFETY: set for the duration of one RARProcessFileW call only.
                if let Err(e) = unsafe { (*out).write_all(data) } {
                    state.write_error = Some(e);
                    return -1;
                }
            }
            1
        }
        sys::UCM_NEEDPASSWORDW => {
            state.password_requested = true;
            match &state.password {
                Some(pw) => {
                    let buf = unsafe { std::slice::from_raw_parts_mut(p1 as *mut libc::wchar_t, p2 as usize) };
                    let n = pw.len().min(buf.len());
                    buf[..n].copy_from_slice(&pw[..n]);
                    if n > 0 {
                        buf[n - 1] = 0;
                    }
                    1
                }
                None => -1,
            }
        }
        sys::UCM_NEEDPASSWORD => {
            state.password_requested = true;
            -1 // the wide variant is always offered first
        }
        sys::UCM_CHANGEVOLUME | sys::UCM_CHANGEVOLUMEW => {
            if p2 == sys::RAR_VOL_NOTIFY { 1 } else { -1 }
        }
        UCM_LARGEDICT => {
            // RAR7 dictionaries above 4 GB: allow them while they fit in half of RAM.
            let dict_bytes = (p1 as u64).saturating_mul(1024);
            if dict_bytes <= crate::fsutil::physical_memory() / 2 { 1 } else { -1 }
        }
        _ => 0,
    }
}

struct Handle {
    h: *mut std::ffi::c_void,
    _state: Box<CbState>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            ffi::close_archive(self.h);
        }
    }
}

fn rar_error(code: c_int, state: &CbState, had_password: bool) -> Error {
    match code {
        sys::ERAR_MISSING_PASSWORD => Error::PasswordRequired,
        sys::ERAR_BAD_PASSWORD => Error::WrongPassword,
        sys::ERAR_BAD_DATA if had_password => Error::WrongPassword,
        sys::ERAR_BAD_DATA => Error::DataError("RAR data".into()),
        sys::ERAR_UNKNOWN_FORMAT | sys::ERAR_BAD_ARCHIVE => Error::Archive("not a valid RAR archive".into()),
        sys::ERAR_EOPEN => Error::Archive("cannot open archive (missing volume?)".into()),
        sys::ERAR_NO_MEMORY => Error::Archive("out of memory".into()),
        _ if state.password_requested && state.password.is_none() => Error::PasswordRequired,
        c => Error::Archive(format!("RAR error {c}")),
    }
}

fn open_handle(path: &Path, mode: c_uint, password: Option<&str>, progress: Option<Arc<Progress>>) -> Result<Handle> {
    let wpath = wide(&path.to_string_lossy());
    let mut state = Box::new(CbState {
        password: password.map(wide),
        password_requested: false,
        out: None,
        write_error: None,
        progress,
    });
    // SAFETY: plain C data; all-zero is the documented initial state.
    let mut data: ffi::OpenArchiveDataEx = unsafe { std::mem::zeroed() };
    data.arc_name_w = wpath.as_ptr();
    data.open_mode = mode;
    data.callback = Some(callback);
    data.user_data = (&mut *state as *mut CbState) as sys::LPARAM;
    // The password is handed over only through UCM_NEEDPASSWORDW (wide chars):
    // RARSetPassword converts through the C locale and mangles non-ASCII passwords.
    let h = unsafe { ffi::open_archive_ex(&mut data) };
    let open_result = data.open_result;
    if h.is_null() || open_result != 0 {
        if !h.is_null() {
            unsafe { ffi::close_archive(h) };
        }
        return Err(rar_error(open_result as c_int, &state, password.is_some()));
    }
    Ok(Handle { h, _state: state })
}

impl Handle {
    fn state(&mut self) -> &mut CbState {
        &mut self._state
    }
}

struct RawHeader {
    entry: Entry,
    redir: c_uint,
}

fn read_header(
    handle: &mut Handle,
    redir_buf: &mut [libc::wchar_t],
    name_buf: &mut [libc::wchar_t],
) -> std::result::Result<Option<RawHeader>, c_int> {
    // SAFETY: plain C data; zeroed is the documented initial state.
    let mut hd: Box<ffi::HeaderDataEx> = Box::new(unsafe { std::mem::zeroed() });
    redir_buf[0] = 0;
    name_buf[0] = 0;
    hd.redir_name = redir_buf.as_mut_ptr();
    hd.redir_name_size = redir_buf.len() as c_uint;
    hd.file_name_ex = name_buf.as_mut_ptr();
    hd.file_name_ex_size = name_buf.len() as c_uint;
    let rc = unsafe { ffi::read_header_ex(handle.h, &mut *hd) };
    if rc == sys::ERAR_END_ARCHIVE {
        return Ok(None);
    }
    if rc != sys::ERAR_SUCCESS {
        return Err(rc);
    }
    // Packed struct: copy fields out by value.
    let (flags, host_os, redir) = (hd.flags, hd.host_os, hd.redir_type);
    let (mtime_low, mtime_high, file_time) = (hd.mtime_low, hd.mtime_high, hd.file_time);
    let (unp_size, unp_size_high, pack_size, pack_size_high) = (hd.unp_size, hd.unp_size_high, hd.pack_size, hd.pack_size_high);
    let (file_attr, file_crc, unp_ver) = (hd.file_attr, hd.file_crc, hd.unp_ver);
    // Long names come through FileNameEx; FileNameW is limited to 1023 characters.
    let name = if name_buf[0] != 0 {
        from_wide(name_buf)
    } else {
        let short = hd.file_name_w;
        from_wide(&short)
    };
    let windows = host_os != HOST_UNIX;
    let is_dir = flags & sys::RHDF_DIRECTORY != 0;
    let kind = match redir {
        REDIR_UNIX_SYMLINK | REDIR_WIN_SYMLINK | REDIR_JUNCTION => EntryKind::Symlink,
        REDIR_HARDLINK => EntryKind::Hardlink,
        _ if is_dir => EntryKind::Dir,
        _ => EntryKind::File,
    };
    let link = (redir != 0).then(|| {
        let t = from_wide(redir_buf);
        if matches!(redir, REDIR_WIN_SYMLINK | REDIR_JUNCTION) {
            t.trim_start_matches("\\??\\").replace('\\', "/")
        } else {
            t
        }
    });
    let nt = ((mtime_high as u64) << 32) | mtime_low as u64;
    let mtime = (nt != 0)
        .then(|| Timestamp::from_nt(nt))
        .flatten()
        .or_else(|| Timestamp::from_dos((file_time >> 16) as u16, file_time as u16));
    let entry = Entry {
        path: normalize_name(&name, windows),
        kind,
        size: ((unp_size_high as u64) << 32) | unp_size as u64,
        packed: Some(((pack_size_high as u64) << 32) | pack_size as u64),
        mtime,
        mode: (!windows).then_some(file_attr),
        crc: Some(file_crc),
        encrypted: flags & sys::RHDF_ENCRYPTED != 0,
        method: Some(if unp_ver >= 50 { "RAR5".into() } else { "RAR".into() }),
        link,
        index: 0,
    };
    Ok(Some(RawHeader { entry, redir }))
}

pub struct RarReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    path: std::path::PathBuf,
    password: Option<String>,
}

impl RarReader {
    pub fn open(path: &Path, password: Option<&str>) -> Result<RarReader> {
        let mut handle = open_handle(path, sys::RAR_OM_LIST, password, None)?;
        let mut entries = Vec::new();
        let mut redir_buf = vec![0 as libc::wchar_t; 4096];
        let mut name_buf = vec![0 as libc::wchar_t; 32768];
        let mut has_encrypted = false;
        loop {
            let header = match read_header(&mut handle, &mut redir_buf, &mut name_buf) {
                Ok(Some(h)) => h,
                Ok(None) => break,
                Err(rc) => {
                    let err = rar_error(rc, handle.state(), password.is_some());
                    if entries.is_empty() || err.needs_password() {
                        return Err(err);
                    }
                    break; // truncated archive: show what we have
                }
            };
            let mut e = header.entry;
            e.index = entries.len();
            has_encrypted |= e.encrypted;
            entries.push(e);
            let rc = unsafe { ffi::process_file_w(handle.h, sys::RAR_SKIP, std::ptr::null(), std::ptr::null()) };
            if rc != sys::ERAR_SUCCESS {
                break;
            }
        }
        let physical_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let info = ArchiveInfo {
            path: path.to_path_buf(),
            format: Some(Format::Rar),
            format_name: "RAR".into(),
            physical_size,
            method: entries.first().and_then(|e| e.method.clone()).unwrap_or_else(|| "RAR".into()),
            solid: false,
            blocks: 0,
            encrypted_headers: password.is_some() && handle.state().password_requested && !has_encrypted,
            has_encrypted,
            comment: None,
        };
        Ok(RarReader {
            info,
            entries,
            path: path.to_path_buf(),
            password: password.map(str::to_string),
        })
    }
}

impl ArchiveReader for RarReader {
    fn info(&self) -> &ArchiveInfo {
        &self.info
    }

    fn entries(&self) -> &[Entry] {
        &self.entries
    }

    fn extract(
        &mut self,
        selection: &Selection,
        sink: &dyn EntrySink,
        progress: &Arc<Progress>,
        _threads: usize,
    ) -> Result<()> {
        let pw = self.password.as_deref();
        let mut handle = open_handle(&self.path, sys::RAR_OM_EXTRACT, pw, Some(progress.clone()))?;
        let mut redir_buf = vec![0 as libc::wchar_t; 4096];
        let mut name_buf = vec![0 as libc::wchar_t; 32768];
        let wanted = selection.count(self.entries.len());
        let mut done = 0usize;
        let mut pos = 0usize;
        while done < wanted {
            progress.checkpoint()?;
            let header = match read_header(&mut handle, &mut redir_buf, &mut name_buf) {
                Ok(Some(h)) => h,
                Ok(None) => break,
                Err(rc) => return Err(rar_error(rc, handle.state(), pw.is_some())),
            };
            let i = pos;
            pos += 1;
            let selected = selection.contains(i);
            let e = self.entries.get(i).cloned().unwrap_or(header.entry);
            let mut op = sys::RAR_SKIP;
            let mut out_box = None;
            if selected {
                done += 1;
                match e.kind {
                    EntryKind::Dir => sink.dir(&e)?,
                    EntryKind::Symlink => {
                        sink.symlink(&e, e.link.as_deref().unwrap_or(""))?;
                    }
                    EntryKind::Hardlink => {
                        let target = normalize_name(e.link.as_deref().unwrap_or(""), header.redir != REDIR_HARDLINK);
                        sink.hardlink(&e, &target)?;
                    }
                    EntryKind::File => {
                        progress.set_current(&e.path);
                        if let Some(out) = sink.file(&e)? {
                            out_box = Some(out);
                            op = sys::RAR_TEST;
                        } else {
                            progress.add_bytes(e.size);
                        }
                    }
                }
                if out_box.is_none() {
                    progress.add_files(1);
                }
            }
            if let Some(out) = out_box.as_mut() {
                let w: &mut dyn Write = &mut **out;
                // Erase the borrow lifetime: the pointer is cleared right after the call.
                let ptr: *mut (dyn Write + '_) = w;
                handle.state().out = Some(unsafe { std::mem::transmute::<*mut (dyn Write + '_), *mut dyn Write>(ptr) });
            }
            let rc = unsafe { ffi::process_file_w(handle.h, op, std::ptr::null(), std::ptr::null()) };
            handle.state().out = None;
            if let Some(err) = handle.state().write_error.take() {
                return Err(progress.map_err(Error::Io(err)));
            }
            if progress.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if rc != sys::ERAR_SUCCESS {
                let err = rar_error(rc, handle.state(), pw.is_some());
                if err.needs_password() {
                    return Err(err);
                }
                progress.error(format!("{}: {err}", e.path));
                drop(out_box);
                if matches!(rc, sys::ERAR_EOPEN | sys::ERAR_BAD_ARCHIVE | sys::ERAR_EREAD) {
                    return Err(err);
                }
                continue;
            }
            if let Some(out) = out_box {
                out.finish()?;
                progress.add_files(1);
            }
        }
        Ok(())
    }
}
