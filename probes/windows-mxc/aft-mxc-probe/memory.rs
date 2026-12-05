use std::mem;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use anyhow::Context;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_JOB_MEMORY,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::protocol::{ALLOCATION, MEMORY_BLOCKED};
use crate::{expect, Fixture, Result};

const LIMIT: usize = 128 * 1024 * 1024;

pub(crate) fn verify(f: &Fixture) -> Result<()> {
    expect(f.guest(&["memory-root"])?, 0, "allocation: committed")?;
    let report = f.helper("memory-launcher").output()?;
    println!("Memory launcher exit: {}", report.status);
    println!(
        "Launcher stdout:\n{}",
        String::from_utf8_lossy(&report.stdout)
    );
    println!(
        "Launcher stderr:\n{}",
        String::from_utf8_lossy(&report.stderr)
    );
    anyhow::ensure!(report.status.success(), "job-limited launcher failed");
    Ok(())
}

pub(crate) fn launcher(f: &Fixture) -> Result<()> {
    let handle = unsafe { CreateJobObjectW(None, None) }.context("CreateJobObjectW")?;
    let job = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let job = HANDLE(job.as_raw_handle());
    let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY;
    limit.JobMemoryLimit = LIMIT;
    let size = mem::size_of_val(&limit) as u32;
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limit as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size,
        )
    }
    .context("SetInformationJobObject(JOB_OBJECT_LIMIT_JOB_MEMORY)")?;
    // The launcher joins before MXC creates the workload: normal job inheritance
    // covers the initial process as well as anything it starts, with no PID race.
    unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) }
        .context("AssignProcessToJobObject(launcher)")?;
    println!("Job commit limit: {LIMIT} bytes; each guest attempts {ALLOCATION} bytes");
    let report = f.guest(&["memory-root"])?;
    unsafe {
        QueryInformationJobObject(
            Some(job),
            JobObjectExtendedLimitInformation,
            (&mut limit as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size,
            None,
        )
    }
    .context("QueryInformationJobObject")?;
    println!(
        "Job memory: limit={} peak={}",
        limit.JobMemoryLimit, limit.PeakJobMemoryUsed
    );
    anyhow::ensure!(limit.JobMemoryLimit == LIMIT && limit.PeakJobMemoryUsed <= LIMIT);
    expect(report, MEMORY_BLOCKED, "allocation: rejected")
}
