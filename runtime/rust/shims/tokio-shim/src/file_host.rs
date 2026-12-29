//! `std::fs` calls these. The read runs on a host thread. This thread polls
//! the other tasks until the bytes are ready.

use lacho_platform_host::HostBytes;

#[no_mangle]
pub unsafe extern "C" fn lacho_file_read(
    path: *const u8,
    path_len: usize,
    offset: i64,
    buf: *mut u8,
    buf_len: usize,
) -> isize {
    if path.is_null() || (buf.is_null() && buf_len != 0) {
        return -1;
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    let read_len = buf_len.min(8 * 1024 * 1024) as i32;
    let id = match lacho_platform_host::file_io(1, path, offset, &[], read_len) {
        Ok((3, id, _)) => id,
        Ok((0, _, bytes)) => return copy_out(&bytes, buf, buf_len),
        _ => return -1,
    };
    wait_bytes(id, buf, buf_len)
}

#[no_mangle]
pub unsafe extern "C" fn lacho_file_write(
    path: *const u8,
    path_len: usize,
    offset: i64,
    buf: *const u8,
    buf_len: usize,
) -> isize {
    if path.is_null() || (buf.is_null() && buf_len != 0) {
        return -1;
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    let input = if buf_len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(buf, buf_len) }
    };
    let id = match lacho_platform_host::file_io(2, path, offset, input, 0) {
        Ok((3, id, _)) => id,
        Ok((0, _, _)) => return buf_len as isize,
        _ => return -1,
    };
    loop {
        match lacho_platform_host::io_poll(id) {
            Ok(HostBytes::Ready(_)) => return buf_len as isize,
            Ok(HostBytes::Pending(_)) => crate::exec::lacho_wait_job(id),
            Err(()) => return -1,
        }
    }
}

unsafe fn wait_bytes(id: i32, buf: *mut u8, buf_len: usize) -> isize {
    loop {
        match lacho_platform_host::io_poll(id) {
            Ok(HostBytes::Ready(bytes)) => return copy_out(&bytes, buf, buf_len),
            Ok(HostBytes::Pending(_)) => crate::exec::lacho_wait_job(id),
            Err(()) => return -1,
        }
    }
}

unsafe fn copy_out(bytes: &[u8], buf: *mut u8, buf_len: usize) -> isize {
    let n = bytes.len().min(buf_len);
    if n > 0 && !buf.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n) };
    }
    n as isize
}

/// Stat, list, rename, and remove. `0` is success, `-1` is failure.
/// `lacho_file_stat` writes the record into `buf` and returns its length.
#[no_mangle]
pub unsafe extern "C" fn lacho_file_stat(
    path: *const u8,
    path_len: usize,
    buf: *mut u8,
    buf_len: usize,
) -> isize {
    if path.is_null() {
        return -1;
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    let id = match lacho_platform_host::file_io(5, path, 0, &[], 64) {
        Ok((3, id, _)) => id,
        Ok((0, _, bytes)) => return copy_out(&bytes, buf, buf_len),
        _ => return -1,
    };
    wait_bytes(id, buf, buf_len)
}

#[no_mangle]
pub unsafe extern "C" fn lacho_file_list(
    path: *const u8,
    path_len: usize,
    buf: *mut u8,
    buf_len: usize,
) -> isize {
    if path.is_null() {
        return -1;
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    let id = match lacho_platform_host::file_io(6, path, 0, &[], buf_len as i32) {
        Ok((3, id, _)) => id,
        Ok((0, _, bytes)) => return copy_out(&bytes, buf, buf_len),
        _ => return -1,
    };
    wait_bytes(id, buf, buf_len)
}

#[no_mangle]
pub unsafe extern "C" fn lacho_file_rename(
    old: *const u8,
    old_len: usize,
    new: *const u8,
    new_len: usize,
) -> isize {
    if old.is_null() || new.is_null() {
        return -1;
    }
    let old = unsafe { std::slice::from_raw_parts(old, old_len) };
    let new = unsafe { std::slice::from_raw_parts(new, new_len) };
    let id = match lacho_platform_host::file_io(7, old, 0, new, 0) {
        Ok((3, id, _)) => id,
        Ok((0, _, _)) => return 0,
        _ => return -1,
    };
    match wait_bytes(id, std::ptr::null_mut(), 0) {
        n if n < 0 => -1,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn lacho_file_remove(
    path: *const u8,
    path_len: usize,
    dir: i32,
) -> isize {
    finish_op(path, path_len, if dir == 0 { 8 } else { 9 }, &[])
}

struct ListedDir {
    names: Vec<(Vec<u8>, u8)>,
    at: usize,
    ent: DirEnt,
}

#[repr(C)]
struct DirEnt {
    d_ino: u64,
    d_type: u8,
    d_name: [u8; 256],
}

extern "C" {
    fn __real_readdir(dirp: *mut u8) -> *mut u8;
    fn __real_closedir(dirp: *mut u8) -> i32;
}

/// Marks a `DIR*` that is a [`ListedDir`]. `fdopendir` (`remove_dir_all`
/// lists folders by descriptor) returns the C library's own, whose address is
/// always even.
const LISTED: usize = 1;

fn listed(dirp: *mut u8) -> Option<*mut ListedDir> {
    (dirp.addr() & LISTED != 0).then(|| dirp.map_addr(|a| a & !LISTED).cast())
}

/// `std::fs::read_dir` calls `opendir`. The listing runs on the host worker.
/// This thread keeps polling other tasks until the names are ready.
#[export_name = "__wrap_opendir"]
pub unsafe extern "C" fn wrap_opendir(path: *const i8) -> *mut u8 {
    if path.is_null() {
        return std::ptr::null_mut();
    }
    let bytes = unsafe { std::ffi::CStr::from_ptr(path) }.to_bytes();
    let mut buf = vec![0u8; 65536];
    let n = unsafe { lacho_file_list(bytes.as_ptr(), bytes.len(), buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return std::ptr::null_mut();
    }
    let n = (n as usize).min(buf.len());
    let mut names = Vec::new();
    let mut i = 0;
    while i + 2 <= n {
        let len = u16::from_le_bytes([buf[i], buf[i + 1]]) as usize;
        i += 2;
        if i + len + 1 > n || len > 255 {
            break;
        }
        names.push((buf[i..i + len].to_vec(), buf[i + len]));
        i += len + 1;
    }
    Box::into_raw(Box::new(ListedDir {
        names,
        at: 0,
        ent: DirEnt {
            d_ino: 1,
            d_type: 0,
            d_name: [0; 256],
        },
    }))
    .cast::<u8>()
    .map_addr(|a| a | LISTED)
}

#[export_name = "__wrap_readdir"]
pub unsafe extern "C" fn wrap_readdir(dirp: *mut u8) -> *mut u8 {
    if dirp.is_null() {
        return std::ptr::null_mut();
    }
    let Some(dir) = listed(dirp) else {
        return unsafe { __real_readdir(dirp) };
    };
    let dir = unsafe { &mut *dir };
    if dir.at >= dir.names.len() {
        return std::ptr::null_mut();
    }
    let (name, kind) = &dir.names[dir.at];
    dir.at += 1;
    dir.ent.d_ino = 1;
    dir.ent.d_type = if *kind == 2 { 3 } else { 4 };
    dir.ent.d_name = [0; 256];
    dir.ent.d_name[..name.len()].copy_from_slice(name);
    &mut dir.ent as *mut DirEnt as *mut u8
}

#[export_name = "__wrap_closedir"]
pub unsafe extern "C" fn wrap_closedir(dirp: *mut u8) -> i32 {
    if dirp.is_null() {
        return 0;
    }
    match listed(dirp) {
        Some(dir) => drop(unsafe { Box::from_raw(dir) }),
        None => return unsafe { __real_closedir(dirp) },
    }
    0
}

unsafe fn finish_op(path: *const u8, path_len: usize, op: i32, input: &[u8]) -> isize {
    if path.is_null() {
        return -1;
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    let id = match lacho_platform_host::file_io(op, path, 0, input, 0) {
        Ok((3, id, _)) => id,
        Ok((0, _, _)) => return 0,
        _ => return -1,
    };
    match wait_bytes(id, std::ptr::null_mut(), 0) {
        n if n < 0 => -1,
        _ => 0,
    }
}
