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
pub mod sha1;

use std::io;
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rustql_engine::Database;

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
/// Each connection runs on its own scoped thread, borrowing `db`.
pub fn serve(db: &Database, listener: TcpListener, cfg: &Config) -> io::Result<()> {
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
            let spawned = thread::Builder::new()
                .name(name.clone())
                .spawn_scoped(s, move || {
                    if let Err(e) = conn::handle(db, stream, cfg) {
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

/// Opens `db_path`, binds `bind:port`, prints `listening on <addr>` to stderr, serves.
pub fn run(db_path: &Path, bind: &str, port: u16, cfg: &Config) -> io::Result<()> {
    let db = Database::open(db_path).map_err(io::Error::other)?;
    let listener = TcpListener::bind((bind, port))?;
    eprintln!("listening on {}", listener.local_addr()?);
    serve(&db, listener, cfg)
}
