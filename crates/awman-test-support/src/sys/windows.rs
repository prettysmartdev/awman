//! Windows: every child runs in its own job object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The child is created suspended,
//! assigned to the job, and only then resumed, so no descendant can start
//! outside the job (design 16.7). Killing = terminating the job.
//!
//! This is the one module of the crate that may use `unsafe`: the job-object
//! API has no safe wrapper in the locked dependency set. Each block says why
//! it is sound.
//!
//! NOT VERIFIED in the WI 0144 foundation container (Linux only); see the
//! step handoff. CI's windows cells compile and run it.

#![allow(unsafe_code)]

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenThread, QueryFullProcessImageNameW, ResumeThread, WaitForSingleObject,
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, THREAD_SUSPEND_RESUME,
};

/// The job object of one supervised child.
#[derive(Debug)]
pub(crate) struct Group {
    job: HANDLE,
    pid: u32,
}

/// Retaining an exited process object prevents its PID being reused while a
/// complete job membership snapshot is verified.
struct ProcessHandle(HANDLE);
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: exclusively owned handle returned by OpenProcess.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a job-object HANDLE is a kernel handle value usable from any
// thread; the struct owns it exclusively and closes it once in Drop.
unsafe impl Send for Group {}
// SAFETY: every method only passes the handle to thread-safe kernel calls.
unsafe impl Sync for Group {}

pub(crate) fn prepare(cmd: &mut Command) {
    cmd.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP);
}

/// Windows standard library handles are created non-inheritable; nothing to do.
pub(crate) fn before_spawn() {}

pub(crate) fn after_spawn(child: &std::process::Child) -> std::io::Result<Group> {
    // SAFETY: null attributes and name are allowed; the result is checked.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let group = Group {
        job,
        pid: child.id(),
    };
    // SAFETY: `info` is a properly sized, zero-initialised plain C struct.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: valid job handle, pointer and size of the matching struct.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both handles are valid and owned for the duration of the call.
    let ok = unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    resume_threads(child.id())?;
    Ok(group)
}

/// Resume every thread of the (suspended) process `pid`.
fn resume_threads(pid: u32) -> std::io::Result<()> {
    // SAFETY: snapshot of all threads; the handle is checked and closed.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: zero-initialised C struct with its size field set as required.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = 0;
    // SAFETY: valid snapshot handle and entry pointer.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: thread ID from the snapshot; the handle is checked and closed.
            unsafe {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    ResumeThread(thread);
                    CloseHandle(thread);
                    resumed += 1;
                }
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: snapshot handle owned here.
    unsafe { CloseHandle(snapshot) };
    if resumed == 0 {
        return Err(std::io::Error::other(
            "could not resume the suspended child",
        ));
    }
    Ok(())
}

impl Group {
    pub(crate) fn id(&self) -> i64 {
        i64::from(self.pid)
    }

    pub(crate) fn kill(&self) {
        // SAFETY: valid job handle owned by self.
        unsafe { TerminateJobObject(self.job, 1) };
    }

    pub(crate) fn terminate(&self) {
        self.kill();
    }

    pub(crate) fn interrupt(&self) {
        // SAFETY: plain call with a process-group ID (the child was created
        // with CREATE_NEW_PROCESS_GROUP, so its pid is the group ID).
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.pid) };
    }

    pub(crate) fn has_members(&self) -> bool {
        self.live_members()
            .map_or(true, |members| !members.is_empty())
    }

    /// Membership/accounting can retain a terminated process object. Check its
    /// signaled handle, and confirm job membership to reject a reused PID.
    pub(crate) fn has_survivors(&self) -> bool {
        self.live_members()
            .map_or(true, |members| !members.is_empty())
    }

    pub(crate) fn survivor_details(&self) -> String {
        match self.live_members() {
            Ok(members) if members.is_empty() => {
                "no live descendants at the follow-up probe".into()
            }
            Ok(members) => members.join("; "),
            Err(error) => format!("job liveness could not be verified: {error}"),
        }
    }

    fn live_members(&self) -> std::io::Result<Vec<String>> {
        for _ in 0..16 {
            let mut exited = std::collections::BTreeSet::new();
            let mut retained = Vec::new();
            let mut live = Vec::new();
            for pid in self.member_ids()? {
                // SAFETY: no inherited handle; only synchronization and query
                // rights for a process named by this owned job.
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        pid,
                    )
                };
                if handle.is_null() {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                        continue; // gone, but not covered by a retained handle
                    }
                    return Err(error);
                }
                let process = ProcessHandle(handle);
                let mut member = 0;
                // SAFETY: owned valid handles and a writable BOOL output.
                if unsafe { IsProcessInJob(process.0, self.job, &mut member) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if member != 0 {
                    // SAFETY: process has SYNCHRONIZE access; zero-duration probe.
                    match unsafe { WaitForSingleObject(process.0, 0) } {
                        WAIT_OBJECT_0 => {
                            exited.insert(pid);
                        }
                        WAIT_TIMEOUT => {
                            let mut name = vec![0u16; 32768];
                            let mut length = name.len() as u32;
                            // SAFETY: output buffer and size agree, handle valid.
                            let image = if unsafe {
                                QueryFullProcessImageNameW(
                                    process.0,
                                    0,
                                    name.as_mut_ptr(),
                                    &mut length,
                                )
                            } != 0
                            {
                                String::from_utf16_lossy(&name[..length as usize])
                            } else {
                                "<image unavailable>".into()
                            };
                            live.push(format!("pid {pid}: {image}"));
                        }
                        _ => return Err(std::io::Error::last_os_error()),
                    }
                }
                retained.push(process);
            }
            if !live.is_empty() {
                return Ok(live);
            }
            // Keep every observed process handle through the second membership
            // query, preventing PID reuse. Any newly forked process forces a
            // fresh pass; an unstable or unreadable job never proves emptiness.
            let current = self.member_ids()?;
            if current.iter().all(|pid| exited.contains(pid)) {
                return Ok(Vec::new());
            }
            drop(retained);
        }
        Err(std::io::Error::other(
            "owned job membership did not stabilize",
        ))
    }

    fn member_ids(&self) -> std::io::Result<Vec<u32>> {
        let until = std::time::Instant::now() + std::time::Duration::from_millis(250);
        super::windows_snapshot::read(
            |slots| {
                let bytes = std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                    + (slots - 1) * std::mem::size_of::<usize>();
                let mut storage = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
                // SAFETY: storage has the alignment and complete variable-length
                // capacity required by the queried C struct.
                let ok = unsafe {
                    QueryInformationJobObject(
                        self.job,
                        JobObjectBasicProcessIdList,
                        storage.as_mut_ptr().cast(),
                        bytes as u32,
                        std::ptr::null_mut(),
                    )
                };
                if ok != 0 {
                    // SAFETY: the query initialized the struct in the aligned buffer.
                    let list =
                        unsafe { &*(storage.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST) };
                    let count = list.NumberOfProcessIdsInList as usize;
                    if count <= slots {
                        // SAFETY: count is bounded by the allocation above.
                        let ids = unsafe {
                            std::slice::from_raw_parts(list.ProcessIdList.as_ptr(), count)
                        };
                        let ids = ids
                            .iter()
                            .map(|&id| u32::try_from(id).map_err(std::io::Error::other))
                            .collect::<std::io::Result<Vec<_>>>()?;
                        return Ok(super::windows_snapshot::Snapshot::List {
                            assigned: list.NumberOfAssignedProcesses as usize,
                            ids,
                        });
                    }
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                        return Err(error);
                    }
                }
                Ok(super::windows_snapshot::Snapshot::MoreData)
            },
            || {
                if std::time::Instant::now() >= until {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
                true
            },
        )
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: closing the owned handle kills any survivor (KILL_ON_JOB_CLOSE).
        unsafe { CloseHandle(self.job) };
    }
}

/// `ERROR_SHARING_VIOLATION`: the executable is still open for writing.
pub(crate) fn is_text_file_busy(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(32)
}

/// Job objects contain every supervised descendant before it starts; the
/// group's accounting probe above is the Windows escape check.
pub(crate) fn escaped_processes(_root: &std::path::Path) -> Vec<crate::Leak> {
    Vec::new()
}
