// used to register the OBSReplayKit-Elevate task so the in-obs lua could relaunch obs elevated without a uac popup on every launch -- removed becuase a hidden, highest-privilege, unconditionally-installed scheduled task is exactly the shape av heuristics flag; only the removal of a task an older release left behind remains
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
use windows::Win32::System::Variant::VARIANT;
use windows::core::BSTR;

// public so the uninstaller and delete_elevation_task share the exact name of whatever older releases may have registered.
pub const TASK_NAME: &str = "OBSReplayKit-Elevate";

// what the task scheduler answers for a task that does not exist
const TASK_NOT_FOUND: i32 = 0x80070002u32 as i32;

// delete the ReplayKit scheduled task through the task scheduler itself. safe when the task is not present.
pub fn delete_elevation_task(log: &mut dyn FnMut(&str)) -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let service: ITaskService = match CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
        {
            Ok(s) => s,
            Err(e) => {
                log(&format!("warn: scheduled task removal failed: {e}"));
                return false;
            }
        };
        let empty = VARIANT::default();
        if let Err(e) = service.Connect(&empty, &empty, &empty, &empty) {
            log(&format!("warn: scheduled task removal failed: {e}"));
            return false;
        }
        let folder = match service.GetFolder(&BSTR::from("\\")) {
            Ok(f) => f,
            Err(e) => {
                log(&format!("warn: scheduled task removal failed: {e}"));
                return false;
            }
        };
        match folder.DeleteTask(&BSTR::from(TASK_NAME), 0) {
            Ok(()) => {
                log(&format!("removed scheduled task '{TASK_NAME}'"));
                true
            }
            Err(e) if e.code().0 == TASK_NOT_FOUND => true,
            Err(e) => {
                log(&format!("warn: scheduled task removal failed: {e}"));
                false
            }
        }
    }
}
