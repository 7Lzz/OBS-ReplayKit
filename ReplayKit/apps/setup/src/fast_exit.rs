// fast process exit helpers for the setup app
use windows::Win32::System::Console::{FreeConsole, GetConsoleWindow};
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

// hide this processs own console window if it has one. --update mode should never show a window regardless of how it was launched.
fn hide_console_window() {
    let hwnd = unsafe { GetConsoleWindow() };
    if !hwnd.0.is_null() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

// headless modes (--update, --cleanup, --uninstall-discord-screenshare) give up their console entirely rather than just hiding it. the helper that spawns us goes away moments after --update closes obs, and if we are still attached to a console that goes down with it, every attached process gets CTRL_CLOSE_EVENT, whose default handler terminates the process outright. that skips every finally block, so obs is already dead and nothing relaunches it. after detaching there is nowhere for console output to go; the log file is the real record for these modes anyway.
pub fn detach_from_console() {
    hide_console_window();
    unsafe {
        let _ = FreeConsole();
    }
}

// terminates at once, so nothing left running in the process can hold its exit
pub fn fast_exit_now(rc: i32) -> ! {
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), rc as u32);
    }
    std::process::exit(rc);
}
