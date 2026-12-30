//! MySQL client/server protocol (4.1+) front end for RustQL.

#[doc(hidden)]
pub mod auth;
#[doc(hidden)]
pub mod conn;
#[doc(hidden)]
pub mod packet;
#[doc(hidden)]
pub mod proto;
#[doc(hidden)]
pub use rustql_engine::sha1;

use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rustql_engine::{Instance, StorageOptions};

/// Server settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `root`'s password; `None` accepts only an empty one.
    pub password: Option<String>,
    /// How long a connection may idle between commands before it is closed.
    pub wait_timeout: Duration,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            password: None,
            wait_timeout: Duration::from_secs(28800),
        }
    }
}

/// Serves connections from `listener` forever (or until accept fails fatally).
/// Each connection runs on its own scoped thread, sharing `instance`.
pub fn serve(instance: Arc<Instance>, listener: TcpListener, cfg: &Config) -> io::Result<()> {
    thread::scope(|s| {
        for (n, stream) in listener.incoming().enumerate() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    // Don't spin if the error persists (e.g. out of descriptors).
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            let name = format!("conn-{n}");
            let instance = Arc::clone(&instance);
            let spawned = thread::Builder::new()
                .name(name.clone())
                .stack_size(rustql_engine::STATEMENT_STACK)
                .spawn_scoped(s, move || {
                    if let Err(e) = conn::handle(instance, stream, cfg) {
                        eprintln!("{name}: {e}");
                    }
                });
            if let Err(e) = spawned {
                eprintln!("cannot start a connection thread: {e}");
            }
        }
        Ok(())
    })
}

/// What the server serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A folder of databases (`*.db`), with none selected at login.
    DataDir(PathBuf),
    /// One database file: its folder is the data folder and its stem is the
    /// database a connection starts in.
    File(PathBuf),
}

/// Opens the instance for `target`, binds `bind:port`, prints the instance's
/// warnings and then `listening on <addr>` to stderr, serves.
pub fn run(target: &Target, bind: &str, port: u16, cfg: &Config) -> io::Result<()> {
    run_with(target, bind, port, cfg, |_| {})
}

/// As `run`, calling `on_open` with the instance once its accounts are
/// enabled, before it prints its warnings and binds.
pub fn run_with(
    target: &Target,
    bind: &str,
    port: u16,
    cfg: &Config,
    on_open: impl FnOnce(&Instance),
) -> io::Result<()> {
    let instance = match target {
        Target::DataDir(dir) => Instance::open(dir, None, StorageOptions::default()),
        Target::File(path) => {
            let dir = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| io::Error::other("the database file name is not valid UTF-8"))?;
            Instance::open(dir, Some(stem), StorageOptions::default())
        }
    }
    .map_err(io::Error::other)?;
    instance
        .enable_accounts(cfg.password.as_deref())
        .map_err(io::Error::other)?;
    on_open(&instance);
    for w in instance.warnings() {
        eprintln!("{w}");
    }
    let listener = TcpListener::bind((bind, port))?;
    eprintln!("listening on {}", listener.local_addr()?);
    serve(instance, listener, cfg)
}
