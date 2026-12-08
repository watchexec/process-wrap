use std::{
	future::Future,
	io::{Error, ErrorKind, Result},
	os::windows::io::{AsRawHandle, BorrowedHandle},
	pin::Pin,
	process::ExitStatus,
	time::Duration,
};

use tokio::{process::Command, task::spawn_blocking};
#[cfg(feature = "tracing")]
use tracing::{debug, instrument};
use windows::Win32::{Foundation::HANDLE, System::Threading::PROCESS_CREATION_FLAGS};

use crate::{
	ChildExitStatus,
	windows::{
		JobObjectHandle, JobPort, RECHECK_INTERVAL, job_creation_flags, make_job_object,
		wait_on_job,
	},
	windows_resume::resume_process,
};

#[cfg(feature = "creation-flags")]
use super::CreationFlags;
#[cfg(feature = "kill-on-drop")]
use super::KillOnDrop;
use super::{ChildWrapper, CommandWrap, CommandWrapper};

/// Wrapper which creates a job object context for a [`Command`].
///
/// This wrapper is only available on Windows.
///
/// It creates a Windows Job Object and associates the [`Command`] to it. This behaves analogously
/// to process groups on Unix or even cgroups on Linux, with the ability to restrict resource use.
/// See [Job Objects](https://docs.microsoft.com/en-us/windows/win32/procthread/job-objects).
///
/// [`CreationFlags`] may be registered before or after [`JobObject`]; process-wrap preserves its flags
/// and distinguishes explicit suspension from the temporary suspension needed for assignment.
///
/// This wrapper provides a child wrapper: [`JobObjectChild`].
///
/// # Example
///
/// ```rust
/// use process_wrap::tokio::{CommandWrap, JobObject};
///
/// let mut command = CommandWrap::with_new("ls", |command| { command.arg("-l"); });
/// command.wrap(JobObject);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct JobObject;

fn user_creation_flags(core: &CommandWrap) -> PROCESS_CREATION_FLAGS {
	#[cfg(feature = "creation-flags")]
	{
		core.get_wrap::<CreationFlags>()
			.map_or(PROCESS_CREATION_FLAGS(0), |flags| {
				PROCESS_CREATION_FLAGS(flags.0)
			})
	}
	#[cfg(not(feature = "creation-flags"))]
	{
		let _ = core;
		PROCESS_CREATION_FLAGS(0)
	}
}

fn terminate_child(child: &mut dyn ChildWrapper) {
	let _ = child.start_kill();
}

fn child_process_handle(child: &dyn ChildWrapper) -> Option<BorrowedHandle<'_>> {
	child.process_handle().or_else(|| {
		child
			.try_inner_child()
			.and_then(|child| child.process_handle())
	})
}

impl CommandWrapper for JobObject {
	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn pre_spawn(&mut self, command: &mut Command, core: &CommandWrap) -> Result<()> {
		let policy = job_creation_flags(user_creation_flags(core));
		command.creation_flags(policy.flags.0);
		Ok(())
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn wrap_child(
		&mut self,
		mut inner: Box<dyn ChildWrapper>,
		core: &CommandWrap,
	) -> Result<Box<dyn ChildWrapper>> {
		#[cfg(feature = "kill-on-drop")]
		let kill_on_drop = core.has_wrap::<KillOnDrop>();
		#[cfg(not(feature = "kill-on-drop"))]
		let kill_on_drop = false;

		let policy = job_creation_flags(user_creation_flags(core));

		#[cfg(feature = "tracing")]
		debug!(
			?kill_on_drop,
			resume_after_assignment = policy.resume_after_assignment,
			"options from other wrappers"
		);

		// Prefer the explicit capability, while preserving composition with transparent wrappers
		// written before `process_handle` was added.
		let handle = match child_process_handle(inner.as_ref()) {
			Some(handle) => HANDLE(handle.as_raw_handle()),
			None => {
				terminate_child(&mut *inner);
				return Err(Error::new(
					ErrorKind::Unsupported,
					"child wrapper does not expose a Windows process handle",
				));
			}
		};

		let job_port = match make_job_object(handle, kill_on_drop) {
			Ok(job_port) => job_port,
			Err(error) => {
				terminate_child(&mut *inner);
				return Err(error);
			}
		};

		if policy.resume_after_assignment {
			// SAFETY: the handle belongs to `inner`, which is still alive.
			if let Err(error) = resume_process(unsafe { BorrowedHandle::borrow_raw(handle.0) }) {
				let _ = job_port.job.terminate(1);
				terminate_child(&mut *inner);
				return Err(error);
			}
		}

		Ok(Box::new(JobObjectChild::new(inner, job_port)))
	}
}

/// Wrapper for `Child` which waits on all processes within the job.
#[derive(Debug)]
pub struct JobObjectChild {
	inner: Box<dyn ChildWrapper>,
	exit_status: ChildExitStatus,
	job_port: JobPort,
}

impl JobObjectChild {
	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(job_port)))]
	pub(crate) fn new(inner: Box<dyn ChildWrapper>, job_port: JobPort) -> Self {
		Self {
			inner,
			exit_status: ChildExitStatus::Running,
			job_port,
		}
	}

	/// Get a handle to the job object this child was assigned to.
	///
	/// Unlike the child, the handle can be cloned and used from other threads, for example to
	/// terminate the job while another thread waits on the child, and it keeps the job open after
	/// the child is dropped. See [`JobObjectHandle`].
	pub fn job_handle(&self) -> &JobObjectHandle {
		&self.job_port.job
	}
}

impl ChildWrapper for JobObjectChild {
	fn inner(&self) -> &dyn ChildWrapper {
		self.inner.as_ref()
	}
	fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
		self.inner.as_mut()
	}
	fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
		let JobPort {
			job,
			completion_port,
		} = self.job_port;
		drop(completion_port);
		// Leak our handle to the job, so it stays open: closing the last one would kill the
		// processes in it if `KillOnDrop` was used, and leave the unwrapped child useless.
		std::mem::forget(job);

		self.inner
	}
	fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
		child_process_handle(self.inner.as_ref())
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn start_kill(&mut self) -> Result<()> {
		self.job_port.job.terminate(1)
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn wait(&mut self) -> Pin<Box<dyn Future<Output = Result<ExitStatus>> + Send + '_>> {
		Box::pin(async {
			if let ChildExitStatus::Exited(status) = &self.exit_status {
				return Ok(*status);
			}

			// Wait for the leader first: by the time it exits, its descendants usually have too.
			let status = self.inner.wait().await?;

			// Block on the port in short turns, from a thread which holds only the port. If this
			// future is dropped, that thread lets go of it shortly after, and it never keeps the
			// job itself open.
			while !self.job_port.job.is_empty()? {
				let completion_port = self.job_port.completion_port.clone();
				spawn_blocking(move || completion_port.wait(RECHECK_INTERVAL)).await??;
			}

			self.exit_status = ChildExitStatus::Exited(status);
			Ok(status)
		})
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
		if let ChildExitStatus::Exited(status) = &self.exit_status {
			return Ok(Some(*status));
		}

		let job_is_empty = wait_on_job(
			&self.job_port.job,
			&self.job_port.completion_port,
			Some(Duration::ZERO),
		)?;
		let Some(status) = self.inner.try_wait()? else {
			return Ok(None);
		};
		if !job_is_empty {
			return Ok(None);
		}

		self.exit_status = ChildExitStatus::Exited(status);
		Ok(Some(status))
	}
}
