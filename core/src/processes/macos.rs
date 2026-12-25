//! Reads the process table with one `sysctl` call. Unlike `libproc`, it also reports the start time of
//! processes that belong to other users.
use super::Process;
use std::{io, mem, ptr};

/// Processes can start between the size query and the read. The kernel then reports ENOMEM.
const READ_ATTEMPTS: usize = 5;
const SPARE_RECORDS: usize = 64;

/// The used fields of `struct kinfo_proc` from `<sys/sysctl.h>`, which the libc crate does not define.
/// `ps` depends on the same layout, and it is identical on Intel and Apple silicon.
#[repr(C)]
struct KinfoProc {
    /// `kp_proc.p_starttime`
    started: libc::timeval,
    _before_id: [u8; 24],
    /// `kp_proc.p_pid`
    id: libc::pid_t,
    _before_parent: [u8; 516],
    /// `kp_eproc.e_ppid`
    parent: libc::pid_t,
    _after_parent: [u8; 84],
}

const _: () = {
    assert!(mem::offset_of!(KinfoProc, id) == 40);
    assert!(mem::offset_of!(KinfoProc, parent) == 560);
    assert!(size_of::<KinfoProc>() == 648);
};

pub fn processes() -> io::Result<Vec<Process>> {
    let records = read_records()?;
    Ok(records.iter().map(process).collect())
}

fn process(record: &KinfoProc) -> Process {
    let libc::timeval { tv_sec, tv_usec } = record.started;
    Process {
        id: record.id,
        parent: record.parent,
        started: format!("{tv_sec}.{tv_usec:06}"),
    }
}

fn read_records() -> io::Result<Vec<KinfoProc>> {
    for _ in 1..READ_ATTEMPTS {
        match read_records_once() {
            Err(error) if error.raw_os_error() == Some(libc::ENOMEM) => {}
            outcome => return outcome,
        }
    }
    read_records_once()
}

fn read_records_once() -> io::Result<Vec<KinfoProc>> {
    let mut records = Vec::with_capacity(count_records()? + SPARE_RECORDS);
    let mut bytes = records.capacity() * size_of::<KinfoProc>();
    // SAFETY: the buffer is valid for writes of `bytes` bytes. The kernel stores the written size in
    // `bytes`, which never exceeds the passed one, and every bit pattern is a valid `KinfoProc`.
    unsafe {
        query_all_processes(records.as_mut_ptr(), &mut bytes)?;
        records.set_len(bytes / size_of::<KinfoProc>());
    }
    Ok(records)
}

fn count_records() -> io::Result<usize> {
    let mut bytes = 0;
    // SAFETY: a null buffer asks only for the size, which is written to `bytes`.
    unsafe { query_all_processes(ptr::null_mut(), &mut bytes)? };
    Ok(bytes / size_of::<KinfoProc>())
}

/// # Safety
/// `buffer` must be null or valid for writes of `bytes` bytes.
unsafe fn query_all_processes(buffer: *mut KinfoProc, bytes: &mut usize) -> io::Result<()> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // SAFETY: `name` and `bytes` are live for the call, the caller guarantees `buffer`, and no new value is set.
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            buffer.cast(),
            bytes,
            ptr::null_mut(),
            0,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
