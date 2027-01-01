use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use chrono::Timelike;
use tracing_subscriber::{filter::Targets, fmt, prelude::*, EnvFilter};

const LOG_DIR: &str = "logs";
const HOUR: u64 = 3600;
const RETENTION_HOURS: u64 = 7 * 24;

fn current_hour() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / HOUR
}

fn filename(hour: u64) -> String {
    let time = chrono::DateTime::from_timestamp((hour * HOUR) as i64, 0).unwrap();
    format!("tdc-{}-{:02}00.log", time.date_naive(), time.hour())
}

fn cleanup() -> io::Result<()> {
    let cutoff = filename(current_hour().saturating_sub(RETENTION_HOURS));
    for entry in fs::read_dir(LOG_DIR)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() != cutoff.len() || name >= cutoff.as_str() || !entry.file_type()?.is_file() {
            continue;
        }
        if chrono::NaiveDateTime::parse_from_str(name, "tdc-%Y-%m-%d-%H%M.log").is_ok()
            && name.ends_with("00.log")
        {
            if let Err(err) = fs::remove_file(entry.path()) {
                eprintln!("Cannot remove expired log {name}: {err}");
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Archive {
    open: Option<(u64, File)>,
}

impl Write for Archive {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let hour = current_hour();
        if self.open.as_ref().map(|(h, _)| *h) != Some(hour) {
            fs::create_dir_all(LOG_DIR)?;
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts.open(Path::new(LOG_DIR).join(filename(hour)))?;
            self.open = Some((hour, file));
        }
        self.open.as_mut().unwrap().1.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some((_, file)) = &mut self.open {
            file.flush()?;
        }
        Ok(())
    }
}

pub fn init(writer: impl for<'a> fmt::MakeWriter<'a> + Send + Sync + 'static) {
    let console = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false).with_writer(writer).with_filter(console))
        .with(fmt::layer()
            .with_writer(Mutex::new(Archive::default()))
            .log_internal_errors(true)
            .with_filter(Targets::new().with_target("tdc_worker", tracing::Level::DEBUG)))
        .init();
    tracing::info!("Worker build {} started, logs in {LOG_DIR} (UTC)", include_str!("../BUILD_NUMBER").trim());
    tokio::spawn(async {
        loop {
            match tokio::task::spawn_blocking(cleanup).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!("Log cleanup failed: {err}"),
                Err(err) => tracing::warn!("Log cleanup task failed: {err}"),
            }
            let next = (current_hour() + 1) * HOUR;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            tokio::time::sleep(Duration::from_secs(next.saturating_sub(now).max(1))).await;
        }
    });
}

const MAX_LOG_LINES: usize = 5000;

static LOG_BUFFER: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
static PARTIAL_LINE: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();

fn get_buffer() -> &'static Mutex<VecDeque<String>> {
    LOG_BUFFER.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)))
}

fn get_partial() -> &'static Mutex<Vec<u8>> {
    PARTIAL_LINE.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Clone)]
pub struct DualWriter;

impl Write for DualWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stdout().write_all(buf);

        if let (Ok(mut partial), Ok(mut logs)) = (get_partial().lock(), get_buffer().lock()) {
            for &b in buf {
                if b == b'\n' {
                    let line = String::from_utf8_lossy(&partial).to_string();
                    partial.clear();
                    if logs.len() >= MAX_LOG_LINES {
                        logs.pop_front();
                    }
                    logs.push_back(line);
                } else if b != b'\r' {
                    partial.push(b);
                }
            }
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stdout().flush();
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DualWriter {
    type Writer = DualWriter;
    fn make_writer(&'a self) -> Self::Writer {
        DualWriter
    }
}

pub fn get_all_logs(max_lines: usize) -> String {
    if let Ok(logs) = get_buffer().lock() {
        let start = logs.len().saturating_sub(max_lines);
        let slice: Vec<&str> = logs.iter().skip(start).map(|s| s.as_str()).collect();
        slice.join("\n")
    } else {
        String::new()
    }
}

pub fn get_logs_for_account(login: &str, max_lines: usize) -> String {
    let tag = format!("[{}]", login.to_lowercase());
    let login_lower = login.to_lowercase();

    if let Ok(logs) = get_buffer().lock() {
        let matching: Vec<&str> = logs
            .iter()
            .filter(|line| {
                let l = line.to_lowercase();
                l.contains(&tag) || l.contains(&login_lower)
            })
            .map(|s| s.as_str())
            .collect();

        if matching.is_empty() {
            return format!("[INFO] [{}] Worker started. Initializing account session...", login);
        }

        let start = matching.len().saturating_sub(max_lines);
        matching[start..].join("\n")
    } else {
        format!("[INFO] [{}] Log buffer lock error", login)
    }
}
