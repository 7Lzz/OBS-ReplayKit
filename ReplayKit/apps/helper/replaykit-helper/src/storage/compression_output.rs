// bounded pipe reader for ffmpeg/ffprobe subprocesses: retains a 64 KiB diagnostic tail and terminates the child if output exceeds 4 MiB
use std::io::{BufReader, Read};
use std::process::Child;

const RETAINED_BYTES: usize = 65_536;
const MAXIMUM_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct CompressionOutput {
    pub text: String,
    pub exceeded: bool,
    pub truncated: bool,
}

pub fn read_bounded<R: Read>(reader: R, kill_on_overflow: Option<&dyn Fn()>) -> CompressionOutput {
    let mut br = BufReader::new(reader);
    let mut buf = [0u8; 4096];
    let mut retained: Vec<u8> = Vec::new();
    let mut total: usize = 0;
    let mut exceeded = false;

    while let Ok(count) = br.read(&mut buf) {
        if count == 0 {
            break;
        }
        if total <= MAXIMUM_BYTES {
            total = total.saturating_add(count);
        }
        if total > MAXIMUM_BYTES && !exceeded {
            exceeded = true;
            if let Some(kill) = kill_on_overflow {
                kill();
            }
        }
        retained.extend_from_slice(&buf[..count]);
        if retained.len() > RETAINED_BYTES {
            let drop_n = retained.len() - RETAINED_BYTES;
            retained.drain(..drop_n);
        }
    }

    CompressionOutput {
        text: String::from_utf8_lossy(&retained).into_owned(),
        exceeded,
        truncated: total > RETAINED_BYTES,
    }
}

pub fn kill_child_pid(pid: u32) {
    crate::win32::force_terminate_and_wait(pid, 1000);
}

pub fn read_bounded_for_child<R: Read>(reader: R, child_pid: u32) -> CompressionOutput {
    let killer = move || kill_child_pid(child_pid);
    read_bounded(reader, Some(&killer))
}

#[allow(dead_code)]
pub fn try_kill_child(child: &mut Child) {
    let _ = child.kill();
}
