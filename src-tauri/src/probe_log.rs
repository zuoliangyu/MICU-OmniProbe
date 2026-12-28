//! 只记录探针操作，不记录 RTT 收发内容。每条写完即关闭文件，进程卡住时仍能查看。
use parking_lot::Mutex;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const LIMIT: u64 = 1024 * 1024;
static FILE: OnceLock<Mutex<PathBuf>> = OnceLock::new();

pub fn init(dir: PathBuf) {
    if let Err(e) = fs::create_dir_all(&dir) {
        log::warn!("创建探针日志目录失败: {e}");
        return;
    }
    let _ = FILE.set(Mutex::new(dir.join("probe.log")));
    record(format_args!(
        "应用启动 v{} pid={}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));
}

pub fn record(message: std::fmt::Arguments<'_>) {
    let Some(file) = FILE.get() else { return };
    let line = format!(
        "{} {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        message.to_string().replace(['\r', '\n'], " ")
    );
    if let Err(e) = append(&file.lock(), line.as_bytes(), LIMIT) {
        log::warn!("写入探针日志失败: {e}");
    }
}

fn append(path: &Path, line: &[u8], limit: u64) -> io::Result<()> {
    if fs::metadata(path).is_ok_and(|m| m.len() + line.len() as u64 > limit) {
        fs::rename(path, path.with_extension("previous.log"))?;
    }
    OpenOptions::new().create(true).append(true).open(path)?.write_all(line)
}

macro_rules! probe_log {
    ($($arg:tt)*) => { $crate::probe_log::record(format_args!($($arg)*)) };
}
pub(crate) use probe_log;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_across_opens_and_keeps_one_previous_file() {
        let path = std::env::temp_dir().join(format!("probe-{}.log", uuid::Uuid::new_v4()));
        let previous = path.with_extension("previous.log");
        append(&path, b"a", 2).unwrap();
        append(&path, b"b", 2).unwrap();
        append(&path, b"cd", 2).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"ab");
        append(&path, b"e", 2).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"cd");
        assert_eq!(fs::read(&path).unwrap(), b"e");
        fs::remove_file(previous).unwrap();
        fs::remove_file(path).unwrap();
    }
}
