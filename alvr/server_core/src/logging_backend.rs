use crate::SESSION_MANAGER;
use alvr_common::{LogEntry, LogSeverity, log::LevelFilter, parking_lot::Mutex};
use alvr_events::{Event, EventType};
use chrono::Local;
use fern::Dispatch;
use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{LazyLock, OnceLock},
};
use tokio::sync::broadcast;

static CHANNEL_CAPACITY: usize = 256;
pub static EVENTS_SENDER: LazyLock<broadcast::Sender<Event>> =
    LazyLock::new(|| broadcast::channel(CHANNEL_CAPACITY).0);
static SESSION_LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();

fn has_event_subscribers() -> bool {
    EVENTS_SENDER.receiver_count() > 0
}

fn dispatch_event(event_type: EventType) {
    #[cfg(feature = "slice-stream-gpl")]
    let is_stats_event = matches!(
        event_type,
        EventType::GraphStatistics(_)
            | EventType::StatisticsSummary(_)
            | EventType::SliceFrameTelemetry(_)
    );
    #[cfg(not(feature = "slice-stream-gpl"))]
    let is_stats_event = matches!(
        event_type,
        EventType::GraphStatistics(_) | EventType::StatisticsSummary(_)
    );
    let has_subscribers = has_event_subscribers();

    if is_stats_event {
        if !has_subscribers {
            return;
        }
        let event = Event {
            timestamp: Local::now().format("%H:%M:%S.%3f").to_string(),
            event_type,
        };
        EVENTS_SENDER.send(event).ok();
        return;
    }

    let log_file = SESSION_LOG_FILE.get();
    if !has_subscribers && log_file.is_none() {
        return;
    }

    let event = Event {
        timestamp: Local::now().format("%H:%M:%S.%3f").to_string(),
        event_type,
    };

    if let Some(file) = log_file {
        writeln!(
            file.lock(),
            "{} [{}] {}",
            event.timestamp,
            event.event_type_string(),
            event.message(),
        )
        .ok();
    }

    if has_subscribers {
        EVENTS_SENDER.send(event).ok();
    }
}

pub fn init_logging(session_log_path: Option<PathBuf>, crash_log_path: Option<PathBuf>) {
    let debug_groups_config = SESSION_MANAGER
        .read()
        .settings()
        .extra
        .logging
        .debug_groups
        .clone();

    let mut log_dispatch = Dispatch::new()
        // Note: meta::target() is in the format <crate>::<module>
        .filter({
            let debug_groups_config = debug_groups_config.clone();
            move |meta| {
                !meta.target().starts_with("mdns_sd")
                    && (meta.level() <= LevelFilter::Info
                        || alvr_common::filter_debug_groups(meta.target(), &debug_groups_config))
            }
        })
        .format(move |out, message, record| {
            let event_type = if record.level() == LevelFilter::Debug
                && alvr_common::is_enabled_debug_group(record.target(), &debug_groups_config)
            {
                EventType::DebugGroup {
                    group: record.target().to_string(),
                    message: message.to_string(),
                }
            } else {
                EventType::Log(LogEntry {
                    severity: LogSeverity::from_log_level(record.level()),
                    content: message.to_string(),
                })
            };
            let event = Event {
                timestamp: Local::now().format("%H:%M:%S.%3f").to_string(),
                event_type,
            };
            out.finish(format_args!(
                "{} [{}] {}",
                event.timestamp,
                event.event_type_string(),
                event.message(),
            ));

            if has_event_subscribers() {
                EVENTS_SENDER.send(event).ok();
            }
        });

    if cfg!(debug_assertions) {
        log_dispatch = log_dispatch.level(LevelFilter::Debug)
    } else {
        log_dispatch = log_dispatch.level(LevelFilter::Info);
    }

    log_dispatch = if let Some(path) = session_log_path {
        let session_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        if let Ok(cloned) = session_file.try_clone() {
            let _ = SESSION_LOG_FILE.set(Mutex::new(cloned));
        }
        log_dispatch.chain(session_file)
    } else if cfg!(target_os = "linux") {
        // this sink is required to make sure all log gets processed and forwarded to the websocket
        log_dispatch.chain(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap(),
        )
    } else {
        log_dispatch.chain(std::io::stdout())
    };

    log_dispatch = if let Some(path) = crash_log_path {
        log_dispatch.chain(
            Dispatch::new()
                .level(LevelFilter::Error)
                .chain(fern::log_file(path).unwrap()),
        )
    } else if cfg!(target_os = "linux") {
        log_dispatch.chain(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap(),
        )
    } else {
        log_dispatch.chain(
            Dispatch::new()
                .level(LevelFilter::Error)
                .chain(std::io::stderr()),
        )
    };

    alvr_events::set_event_callback(dispatch_event, has_event_subscribers);

    log_dispatch.apply().unwrap();

    fn popup_callback(title: &str, message: &str, severity: LogSeverity) {
        let level = match severity {
            LogSeverity::Error => rfd::MessageLevel::Error,
            LogSeverity::Warning => rfd::MessageLevel::Warning,
            LogSeverity::Info | LogSeverity::Debug => rfd::MessageLevel::Info,
        };

        rfd::MessageDialog::new()
            .set_title(title)
            .set_description(message)
            .set_level(level)
            .show();
    }
    alvr_common::set_popup_callback(popup_callback);

    alvr_common::set_panic_hook();
}
