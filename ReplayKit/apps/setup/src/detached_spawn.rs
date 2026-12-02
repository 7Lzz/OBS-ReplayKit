// relaunches this exe as a process with no console and no job-object membership, so the install cannot be torn down by whatever happens to OBS. the helper that starts an update goes away moments after the installer closes obs, and anything the installer inherited from it -- a console it shares, a job it was created inside -- takes the installer down with it. both of those are decided at CreateProcess time and cannot be shed afterwards, which is why this is a relaunch rather than a flag.
use crate::win32;
use crate::win32_args;
use replaykit_shared::values::TEMP_LAYOUT_UPDATE_PID_FILE;
use replaykit_shared::windows_env;
use std::fs;
use std::path::Path;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
    CreateProcessW, DETACHED_PROCESS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{PCWSTR, PWSTR};

// the flag the relaunched copy carries so it knows it is already detached and does the work instead of relaunching again.
pub const DETACHED_FLAG: &str = "--detached";

// the helper watches the detached worker, which may outlive the launcher.
pub fn write_pid(pid: u32, attempt_id: &str) {
    let Ok(file_name) = windows_env::update_file(TEMP_LAYOUT_UPDATE_PID_FILE, attempt_id) else {
        return;
    };
    let path = windows_env::temp_logs().join(file_name);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let temporary = path.with_file_name(format!(
        "{}.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("pid"),
        uuid::Uuid::new_v4().simple()
    ));
    let _ = fs::write(&temporary, pid.to_string().as_bytes())
        .and_then(|_| win32::move_file_replace(&temporary, &path));
    let _ = fs::remove_file(&temporary);
}

// returns the new pid, or 0 when the relaunch could not be made. a breakaway is refused when the job we are in does not permit it, so that failure is retried without the flag -- losing job independence but keeping the detached console, which is still better than running inline.
pub fn relaunch(args: &[String]) -> u32 {
    let exe = win32::current_exe_path();
    let exe_str = exe.to_string_lossy().into_owned();
    let mut passthrough = args.to_vec();
    passthrough.push(DETACHED_FLAG.to_string());
    let command_line = format!(
        "{} {}",
        win32_args::build(&[&exe_str]),
        win32_args::build_owned(&passthrough)
    );

    let pid = spawn(
        &command_line,
        &exe,
        DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB | CREATE_NEW_PROCESS_GROUP,
    );
    if pid != 0 {
        return pid;
    }
    spawn(&command_line, &exe, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
}

// starts another program the same detached way, with the rights of this process; 0 when it could not be started
pub fn start(exe: &Path, arguments: &str, below_normal: bool) -> u32 {
    let exe_str = exe.to_string_lossy().into_owned();
    let command_line = if arguments.is_empty() {
        win32_args::build(&[&exe_str])
    } else {
        format!("{} {arguments}", win32_args::build(&[&exe_str]))
    };
    let mut flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    if below_normal {
        flags |= BELOW_NORMAL_PRIORITY_CLASS;
    }
    let pid = spawn(&command_line, exe, flags | CREATE_BREAKAWAY_FROM_JOB);
    if pid != 0 {
        return pid;
    }
    spawn(&command_line, exe, flags)
}

fn spawn(command_line: &str, exe_path: &Path, flags: PROCESS_CREATION_FLAGS) -> u32 {
    let mut cmd = win32::wide(command_line);
    let cwd = exe_path.parent().map(win32::wide_path);
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            None,
            cwd.as_ref().map(|v| PCWSTR(v.as_ptr())).unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
    };
    if ok.is_err() {
        return 0;
    }
    let pid = pi.dwProcessId;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    pid
}
