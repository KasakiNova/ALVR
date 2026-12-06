mod firewall;
mod openvr_drivers;
mod openvrpaths;

pub use firewall::*;
pub use openvr_drivers::*;
pub use openvrpaths::*;

use alvr_common::{
    ConnectionState,
    anyhow::{Result, bail},
    error, info,
    parking_lot::{Condvar, Mutex},
};
use alvr_events::EventType;
use alvr_packets::{ClientConnectionsAction, PathSegment, PathValuePair};
use alvr_session::{ClientConnectionConfig, SessionConfig, Settings};
use serde_json as json;
use std::{
    collections::{HashMap, hash_map::Entry},
    fmt::{self, Debug},
    fs,
    io::Write,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn save_session_atomic(session: &SessionConfig, path: &Path) -> Result<()> {
    let serialized = json::to_string_pretty(session)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session.json");
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all().ok();
    }

    if let Err(rename_err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, serialized.as_bytes()).map_err(|_| rename_err)?;
    }

    Ok(())
}

struct SessionSaverState {
    pending: Option<SessionConfig>,
    writing: bool,
    closed: bool,
}

struct SessionSaver {
    path: PathBuf,
    state: Arc<(Mutex<SessionSaverState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl SessionSaver {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Arc::new((
                Mutex::new(SessionSaverState {
                    pending: None,
                    writing: false,
                    closed: false,
                }),
                Condvar::new(),
            )),
            worker: Mutex::new(None),
        }
    }

    fn enqueue(&self, session: SessionConfig) {
        {
            let mut guard = self.state.0.lock();
            guard.pending = Some(session);
            self.state.1.notify_one();
        }

        let mut worker_guard = self.worker.lock();
        if worker_guard.is_none() {
            let path = self.path.clone();
            let state = Arc::clone(&self.state);
            *worker_guard = Some(thread::spawn(move || {
                loop {
                    let next_session = {
                        let mut guard = state.0.lock();
                        while guard.pending.is_none() && !guard.closed {
                            state.1.wait(&mut guard);
                        }
                        if let Some(session) = guard.pending.take() {
                            guard.writing = true;
                            Some(session)
                        } else {
                            break;
                        }
                    };

                    if let Some(session) = next_session {
                        if let Err(e) = save_session_atomic(&session, &path) {
                            error!("Failed to save session.json: {e}");
                        }
                        let mut guard = state.0.lock();
                        guard.writing = false;
                        if guard.pending.is_none() {
                            state.1.notify_all();
                        }
                    }
                }
            }));
        }
    }

    fn flush(&self) {
        let mut guard = self.state.0.lock();
        while guard.pending.is_some() || guard.writing {
            self.state.1.wait(&mut guard);
        }
    }
}

impl Drop for SessionSaver {
    fn drop(&mut self) {
        {
            let mut guard = self.state.0.lock();
            guard.closed = true;
            self.state.1.notify_all();
        }

        if let Some(handle) = self.worker.lock().take() {
            handle.join().ok();
        }
    }
}

// SessionConfig wrapper that saves session.json on destruction.
pub struct SessionLock<'a> {
    session_desc: &'a mut SessionConfig,
    saver: Option<&'a SessionSaver>,
    settings: &'a mut Arc<Settings>,
}

impl Deref for SessionLock<'_> {
    type Target = SessionConfig;
    fn deref(&self) -> &SessionConfig {
        self.session_desc
    }
}

impl DerefMut for SessionLock<'_> {
    fn deref_mut(&mut self) -> &mut SessionConfig {
        self.session_desc
    }
}

impl Drop for SessionLock<'_> {
    fn drop(&mut self) {
        if let Some(saver) = self.saver {
            saver.enqueue(self.session_desc.clone());
        }

        *self.settings = Arc::new(self.session_desc.to_settings());
        alvr_events::send_event(EventType::Session(Box::new(self.session_desc.clone())));
    }
}

// Correct usage:
// SessionManager should be used behind a Mutex. Each write of the session should be preceded by a
// read, within the same lock.
// fixme: the dashboard is doing this wrong because it is holding its own session state. If read and
// write need to happen on separate threads, a critical region should be implemented.
pub struct ServerSessionManager {
    session_config: SessionConfig,
    settings: Arc<Settings>,
    session_path: Option<PathBuf>,
    saver: Option<SessionSaver>,
}

impl ServerSessionManager {
    pub fn new(session_path: Option<PathBuf>) -> Self {
        let session_config = if let Some(session_path) = &session_path {
            let config_dir = session_path.parent().unwrap();
            fs::create_dir_all(config_dir).ok();
            Self::load_session(session_path, config_dir)
        } else {
            SessionConfig::default()
        };

        let saver = session_path.clone().map(SessionSaver::new);

        Self {
            settings: Arc::new(session_config.to_settings()),
            session_config,
            session_path,
            saver,
        }
    }

    fn load_session(session_path: &Path, config_dir: &Path) -> SessionConfig {
        let session_string = fs::read_to_string(session_path).unwrap_or_default();

        if session_string.is_empty() {
            return SessionConfig::default();
        }

        let session_json = json::from_str::<json::Value>(&session_string)
            .unwrap_or_else(|e| {
                error!(
                    "{} {} {}\n{}",
                    "Failed to load session.json.",
                    "Its contents will be reset and the original file content stored as session_invalid.json.",
                    "See error message below for details:",
                    e
                );
                json::Value::Null
            });

        if session_json.is_null() {
            fs::write(config_dir.join("session_invalid.json"), &session_string).ok();
            return SessionConfig::default();
        }

        json::from_value(session_json.clone()).unwrap_or_else(|_| {
            fs::write(config_dir.join("session_old.json"), &session_string).ok();
            let mut session_desc = SessionConfig::default();
            match session_desc.merge_from_json(&session_json) {
                Ok(_) => info!(
                    "{} {}",
                    "Session extrapolated successfully.",
                    "Old session.json is stored as session_old.json"
                ),
                Err(e) => error!(
                    "{} {} {}",
                    "Error while extrapolating session.",
                    "Old session.json is stored as session_old.json.",
                    e
                ),
            }
            // not essential, but useful to avoid duplicated errors
            save_session_atomic(&session_desc, session_path).ok();

            session_desc
        })
    }

    // prefer settings()
    pub fn session(&self) -> &SessionConfig {
        &self.session_config
    }

    pub fn session_mut(&mut self) -> SessionLock<'_> {
        SessionLock {
            session_desc: &mut self.session_config,
            saver: self.saver.as_ref(),
            settings: &mut self.settings,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn settings_arc(&self) -> Arc<Settings> {
        Arc::clone(&self.settings)
    }

    pub fn flush_session(&self) {
        if let Some(saver) = &self.saver {
            saver.flush();
        }
    }

    // Note: "value" can be any session subtree, in json format.
    pub fn set_session_values(&mut self, descs: Vec<PathValuePair>) -> Result<()> {
        let mut session_json = serde_json::to_value(self.session_config.clone()).unwrap();

        for desc in descs {
            let mut session_ref = &mut session_json;
            for segment in &desc.path {
                let next = match segment {
                    PathSegment::Name(name) => session_ref.get_mut(name),
                    PathSegment::Index(index) => session_ref.get_mut(index),
                };
                session_ref = match next {
                    Some(value) => value,
                    None => bail!(
                        "path \"{}\": segment {segment} not found",
                        alvr_packets::path_to_string(&desc.path)
                    ),
                };
            }
            *session_ref = desc.value.clone();
        }

        // session_json has been updated
        self.session_config = serde_json::from_value(session_json)?;
        self.settings = Arc::new(self.session_config.to_settings());

        if let Some(saver) = &self.saver {
            saver.enqueue(self.session_config.clone());
        }

        alvr_events::send_event(EventType::Session(Box::new(self.session_config.clone())));

        Ok(())
    }

    pub fn client_list(&self) -> &HashMap<String, ClientConnectionConfig> {
        &self.session_config.client_connections
    }

    pub fn update_client_connections(&mut self, hostname: String, action: ClientConnectionsAction) {
        let mut client_connections = self.session_config.client_connections.clone();

        let maybe_client_entry = client_connections.entry(hostname);

        let mut updated = false;
        match action {
            ClientConnectionsAction::AddIfMissing {
                trusted,
                manual_ips,
            } => {
                if let Entry::Vacant(new_entry) = maybe_client_entry {
                    let client_connection_desc = ClientConnectionConfig {
                        display_name: "Unknown".into(),
                        current_ip: None,
                        manual_ips: manual_ips.into_iter().collect(),
                        trusted,
                        connection_state: ConnectionState::Disconnected,
                    };
                    new_entry.insert(client_connection_desc);

                    updated = true;
                }
            }
            ClientConnectionsAction::SetDisplayName(name) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().display_name = name;

                    updated = true;
                }
            }
            ClientConnectionsAction::Trust => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().trusted = true;

                    updated = true;
                }
            }
            ClientConnectionsAction::SetManualIps(ips) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().manual_ips = ips.into_iter().collect();

                    updated = true;
                }
            }
            ClientConnectionsAction::RemoveEntry => {
                if let Entry::Occupied(entry) = maybe_client_entry {
                    entry.remove_entry();

                    updated = true;
                }
            }
            ClientConnectionsAction::UpdateCurrentIp(current_ip) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry
                    && entry.get().current_ip != current_ip
                {
                    entry.get_mut().current_ip = current_ip;

                    updated = true;
                }
            }
            ClientConnectionsAction::SetConnectionState(state) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry
                    && entry.get().connection_state != state
                {
                    entry.get_mut().connection_state = state;

                    updated = true;
                }
            }
        }

        if updated {
            self.session_config.client_connections = client_connections;

            if let Some(saver) = &self.saver {
                saver.enqueue(self.session_config.clone());
            }
            alvr_events::send_event(EventType::Session(Box::new(self.session_config.clone())));
        }
    }

    pub fn client_hostnames(&self) -> Vec<String> {
        self.session_config
            .client_connections
            .keys()
            .cloned()
            .collect()
    }

    // Run at the start of dashboard or server
    pub fn clean_client_list(&mut self) {
        let connections = self.client_list().clone();
        for (hostname, connection) in connections {
            if connection.trusted {
                self.update_client_connections(
                    hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected),
                )
            } else {
                self.update_client_connections(hostname, ClientConnectionsAction::RemoveEntry);
            }
        }

        for hostname in self.client_hostnames() {
            self.update_client_connections(
                hostname.clone(),
                ClientConnectionsAction::UpdateCurrentIp(None),
            );
        }
    }
}

impl Debug for ServerSessionManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.session_path)
    }
}
