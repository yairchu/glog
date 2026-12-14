//! Keep a detached Git process and its transport helpers in one Windows job.
use std::{
    io,
    mem::size_of,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command},
    ptr,
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            OpenThread, ResumeThread, CREATE_SUSPENDED, DETACHED_PROCESS, THREAD_SUSPEND_RESUME,
        },
    },
};

pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, OwnedHandle)> {
    let job = create()?;
    // Put Git in the job before it can start a helper that would escape it.
    let mut child = command
        .creation_flags(DETACHED_PROCESS | CREATE_SUSPENDED)
        .spawn()?;
    // SAFETY: both owned handles remain valid during the call.
    let assigned = unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    let started = if assigned == 0 {
        Err(io::Error::last_os_error())
    } else {
        resume(child.id())
    };
    if let Err(error) = started {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, job))
}

fn create() -> io::Result<OwnedHandle> {
    // SAFETY: null arguments request an unnamed, non-inheritable handle.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call returned a new handle that we own.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the buffer has the layout and size required by this information class.
    let configured = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

fn resume(pid: u32) -> io::Result<()> {
    // Stable std::process exposes the process handle. Find its initial
    // thread in a snapshot while it is still suspended.
    // SAFETY: this requests a system-wide thread snapshot.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call returned a new handle that we own.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot is live and entry has its required size.
    unsafe {
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 && entry.th32OwnerProcessID != pid {
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        if found == 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let thread = OwnedHandle::from_raw_handle(raw);
        if ResumeThread(thread.as_raw_handle()) == u32::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn terminate(job: &OwnedHandle) -> bool {
    // SAFETY: job is a live handle created by CreateJobObjectW.
    unsafe { TerminateJobObject(job.as_raw_handle(), 1) != 0 }
}
