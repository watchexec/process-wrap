//! Resuming a process that was created suspended.

use std::{
	io::{Error, Result},
	os::windows::io::{AsRawHandle, BorrowedHandle},
};

#[cfg(feature = "tracing")]
use tracing::instrument;
use windows::core::NTSTATUS;

mod ntdll {
	// NtResumeProcess isn't in the Win32 metadata the windows crate is generated from, so it's
	// declared here. It has been exported by ntdll with this signature since Windows XP.
	windows::core::link!("ntdll.dll" "system" fn NtResumeProcess(process_handle: *mut core::ffi::c_void) -> windows::core::NTSTATUS);
}

/// Resume a process that was created suspended.
///
/// A process created with `CREATE_SUSPENDED` doesn't run until it's resumed. This resumes it,
/// given a handle to it such as the one from `ChildWrapper::process_handle()`.
/// It's for when you asked for that yourself with `CreationFlags(CREATE_SUSPENDED)`, with or
/// without `JobObject`: when `JobObject` adds the flag on its own, it also resumes the process.
///
/// Every thread of the process has its suspend count decremented by one, so a thread suspended
/// more than once stays suspended. Calling this on a process that isn't suspended does nothing.
///
/// This uses `NtResumeProcess` from ntdll, which takes a single call no matter how many threads
/// the process or the system has.
#[cfg_attr(feature = "tracing", instrument(level = "debug"))]
pub fn resume_process(process: BorrowedHandle<'_>) -> Result<()> {
	// SAFETY: the handle is borrowed, so it stays open for the duration of the call. A handle to
	// something other than a process makes the call fail rather than misbehave.
	let status: NTSTATUS = unsafe { ntdll::NtResumeProcess(process.as_raw_handle()) };
	status.ok().map_err(Error::other)
}
