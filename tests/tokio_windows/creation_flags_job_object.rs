use std::{
	io::{Error, ErrorKind},
	process::ExitStatus,
	time::Instant,
};

use windows::Win32::System::Threading::{
	CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_CREATION_FLAGS,
};

use super::{prelude::*, windows_thread::process_has_suspended_thread};

const EXIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Order {
	CreationFlagsFirst,
	JobObjectFirst,
}

fn command(flags: PROCESS_CREATION_FLAGS, order: Order) -> CommandWrap {
	let mut command = CommandWrap::with_new("cmd.exe", |command| {
		command.args(["/D", "/S", "/C", "exit /b 0"]);
	});
	match order {
		Order::CreationFlagsFirst => {
			command.wrap(CreationFlags(flags.0)).wrap(JobObject);
		}
		Order::JobObjectFirst => {
			command.wrap(JobObject).wrap(CreationFlags(flags.0));
		}
	}
	command
}

async fn wait_for_exit(child: &mut dyn ChildWrapper) -> Result<ExitStatus> {
	let deadline = Instant::now() + EXIT_TIMEOUT;
	loop {
		if let Some(status) = child.try_wait()? {
			return Ok(status);
		}
		if Instant::now() >= deadline {
			let _ = child.start_kill();
			return Err(Error::new(ErrorKind::TimedOut, "child did not exit"));
		}
		sleep(Duration::from_millis(10)).await;
	}
}

#[tokio::test]
async fn preserves_flags_and_resumes_in_both_orders() -> Result<()> {
	let flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
	for order in [Order::CreationFlagsFirst, Order::JobObjectFirst] {
		let mut command = command(flags, order);
		assert_eq!(command.get_wrap::<CreationFlags>().unwrap().0, flags.0);
		let mut child = command.spawn_with(|command| {
			let mut child = command.spawn()?;
			let suspended = match process_has_suspended_thread(
				child
					.id()
					.expect("a newly spawned child exposes its process ID before it is reaped"),
			) {
				Ok(suspended) => suspended,
				Err(error) => {
					let _ = child.start_kill();
					return Err(error);
				}
			};
			if suspended {
				Ok(child)
			} else {
				let _ = child.start_kill();
				Err(Error::other("child was not created suspended"))
			}
		})?;
		assert_eq!(command.get_wrap::<CreationFlags>().unwrap().0, flags.0);
		assert!(wait_for_exit(&mut *child).await?.success());
	}
	Ok(())
}

#[tokio::test]
async fn leaves_explicit_suspension_in_both_orders() -> Result<()> {
	let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
	for order in [Order::CreationFlagsFirst, Order::JobObjectFirst] {
		let mut command = command(flags, order);
		let mut child = command.spawn()?;
		let remained_suspended = match process_has_suspended_thread(
			child
				.id()
				.expect("a newly spawned child exposes its process ID before it is reaped"),
		) {
			Ok(suspended) => suspended,
			Err(error) => {
				let _ = child.start_kill();
				return Err(error);
			}
		};
		child.start_kill()?;
		let _ = wait_for_exit(&mut *child).await?;
		assert!(remained_suspended);
		assert_eq!(command.get_wrap::<CreationFlags>().unwrap().0, flags.0);
	}
	Ok(())
}

#[tokio::test]
async fn creation_flags_alone_reach_the_process() -> Result<()> {
	// Without JobObject, nothing resumes the child, so it stays suspended.
	let mut command = CommandWrap::with_new("cmd.exe", |command| {
		command.args(["/D", "/S", "/C", "exit /b 0"]);
	});
	command.wrap(CreationFlags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0));
	let mut child = command.spawn()?;
	let suspended = process_has_suspended_thread(child.id().expect("the child is running"));
	child.start_kill()?;
	assert!(suspended?, "child was not created suspended");
	Ok(())
}

/// Check the child is suspended, resume it with `resume_process`, and wait for it to exit.
async fn resume_and_wait(child: &mut dyn ChildWrapper) -> Result<ExitStatus> {
	let resumed = (|| {
		if !process_has_suspended_thread(
			child
				.id()
				.expect("a newly spawned child exposes its process ID before it is reaped"),
		)? {
			return Err(Error::other("child was not created suspended"));
		}
		let handle = child
			.process_handle()
			.ok_or_else(|| Error::other("child has no process handle"))?;
		resume_process(handle)
	})();
	if let Err(error) = resumed {
		let _ = child.start_kill();
		return Err(error);
	}
	wait_for_exit(child).await
}

#[tokio::test]
async fn resume_process_runs_explicitly_suspended_child_in_both_orders() -> Result<()> {
	let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
	for order in [Order::CreationFlagsFirst, Order::JobObjectFirst] {
		let mut child = command(flags, order).spawn()?;
		assert!(resume_and_wait(&mut *child).await?.success());
	}
	Ok(())
}

#[tokio::test]
async fn resume_process_runs_suspended_child_without_job_object() -> Result<()> {
	let mut command = CommandWrap::with_new("cmd.exe", |command| {
		command.args(["/D", "/S", "/C", "exit /b 0"]);
	});
	command.wrap(CreationFlags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0));
	let mut child = command.spawn()?;
	assert!(resume_and_wait(&mut *child).await?.success());
	Ok(())
}
