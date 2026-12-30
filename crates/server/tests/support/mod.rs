//! A minimal MySQL protocol client for the server's integration tests.

#![allow(dead_code)]

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rustql_engine::{Database, Instance, StorageOptions};
use rustql_server::Config;
use rustql_server::auth::native_password_response;
use rustql_server::packet::PacketIo;
use rustql_server::proto::*;

/// An error the server answered a connect with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerErr {
    pub code: u16,
    pub state: String,
    pub msg: String,
}

/// One result of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Ok {
        affected: u64,
        last_insert_id: u64,
        status: u16,
    },
    Rows {
        /// (name, type byte, flags)
        columns: Vec<(String, u8, u16)>,
        rows: Vec<Vec<Option<String>>>,
        status: u16,
    },
    Err {
        code: u16,
        state: String,
        msg: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ClientOpts {
    pub multi_statements: bool,
    pub deprecate_eof: bool,
    /// `"mysql_native_password"`, or `"caching_sha2_password"` to force an auth switch.
    pub plugin: &'static str,
}

impl Default for ClientOpts {
    fn default() -> ClientOpts {
        ClientOpts {
            multi_statements: false,
            deprecate_eof: true,
            plugin: AUTH_PLUGIN,
        }
    }
}

pub struct Client {
    io: PacketIo<TcpStream>,
    /// The negotiated capabilities (client's & server's).
    pub caps: u32,
    /// The connection id from the handshake.
    pub thread_id: u32,
}

fn parse_err(p: &[u8]) -> ServerErr {
    let code = u16::from_le_bytes([p[1], p[2]]);
    let (state, msg) = if p.get(3) == Some(&b'#') {
        (
            String::from_utf8_lossy(&p[4..9]).into_owned(),
            String::from_utf8_lossy(&p[9..]).into_owned(),
        )
    } else {
        (String::new(), String::from_utf8_lossy(&p[3..]).into_owned())
    };
    ServerErr { code, state, msg }
}

fn err_reply(p: &[u8]) -> Reply {
    let ServerErr { code, state, msg } = parse_err(p);
    Reply::Err { code, state, msg }
}

/// Parses an OK packet (header 0x00 or 0xFE): (affected, last insert id, status).
fn parse_ok(p: &[u8]) -> (u64, u64, u16) {
    let mut pos = 1;
    let affected = read_lenenc_int(p, &mut pos).unwrap();
    let last = read_lenenc_int(p, &mut pos).unwrap();
    let status = u16::from_le_bytes([p[pos], p[pos + 1]]);
    (affected, last, status)
}

fn cstr(p: &[u8], pos: &mut usize) -> String {
    let end = p[*pos..].iter().position(|&b| b == 0).unwrap() + *pos;
    let s = String::from_utf8_lossy(&p[*pos..end]).into_owned();
    *pos = end + 1;
    s
}

fn proto_err(e: ProtoError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

impl Client {
    /// Connects and logs in, panicking on an I/O error.
    pub fn connect(
        addr: SocketAddr,
        user: &str,
        password: &str,
        db: Option<&str>,
        opts: ClientOpts,
    ) -> Result<Client, ServerErr> {
        Client::try_connect(addr, user, password, db, opts).expect("connect I/O")
    }

    pub fn try_connect(
        addr: SocketAddr,
        user: &str,
        password: &str,
        db: Option<&str>,
        opts: ClientOpts,
    ) -> io::Result<Result<Client, ServerErr>> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut io = PacketIo::new(stream);
        let hs = io.read_packet()?;
        if hs[0] == 0xFF {
            return Ok(Err(parse_err(&hs)));
        }
        assert_eq!(hs[0], 10, "protocol version");
        let mut pos = 1;
        let _version = cstr(&hs, &mut pos);
        let thread_id = u32::from_le_bytes(hs[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let mut scramble = [0u8; 20];
        scramble[..8].copy_from_slice(&hs[pos..pos + 8]);
        pos += 9;
        let caps_lo = u16::from_le_bytes([hs[pos], hs[pos + 1]]) as u32;
        pos += 2 + 1 + 2; // caps low, charset, status
        let caps_hi = u16::from_le_bytes([hs[pos], hs[pos + 1]]) as u32;
        pos += 2 + 1 + 10; // caps high, auth data length, reserved
        scramble[8..].copy_from_slice(&hs[pos..pos + 12]);
        let server_caps = caps_lo | caps_hi << 16;

        let mut caps = CLIENT_LONG_PASSWORD
            | CLIENT_PROTOCOL_41
            | CLIENT_TRANSACTIONS
            | CLIENT_SECURE_CONNECTION
            | CLIENT_MULTI_RESULTS
            | CLIENT_PLUGIN_AUTH
            | CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA;
        if opts.multi_statements {
            caps |= CLIENT_MULTI_STATEMENTS;
        }
        if opts.deprecate_eof {
            caps |= CLIENT_DEPRECATE_EOF;
        }
        if db.is_some() {
            caps |= CLIENT_CONNECT_WITH_DB;
        }
        let auth = if opts.plugin == AUTH_PLUGIN {
            native_password_response(password, &scramble)
        } else if password.is_empty() {
            Vec::new()
        } else {
            vec![0x5A; 32] // what a caching_sha2_password answer looks like
        };
        let mut p = Vec::new();
        p.extend_from_slice(&caps.to_le_bytes());
        p.extend_from_slice(&(16u32 << 20).to_le_bytes());
        p.push(CHARSET_UTF8MB4);
        p.extend_from_slice(&[0; 23]);
        p.extend_from_slice(user.as_bytes());
        p.push(0);
        write_lenenc_str(&mut p, &auth);
        if let Some(db) = db {
            p.extend_from_slice(db.as_bytes());
            p.push(0);
        }
        p.extend_from_slice(opts.plugin.as_bytes());
        p.push(0);
        io.write_packet(&p)?;
        io.flush()?;

        let mut reply = io.read_packet()?;
        if reply[0] == 0xFE {
            let mut pos = 1;
            let plugin = cstr(&reply, &mut pos);
            assert_eq!(plugin, AUTH_PLUGIN);
            let fresh: [u8; 20] = reply[pos..pos + 20].try_into().unwrap();
            assert_ne!(fresh, scramble, "auth switch needs a fresh scramble");
            io.write_packet(&native_password_response(password, &fresh))?;
            io.flush()?;
            reply = io.read_packet()?;
        }
        match reply[0] {
            0x00 => Ok(Ok(Client {
                io,
                caps: caps & server_caps,
                thread_id,
            })),
            0xFF => Ok(Err(parse_err(&reply))),
            b => panic!("unexpected login reply 0x{b:02X}"),
        }
    }

    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        self.io.reset_seq();
        self.io.write_packet(payload)?;
        self.io.flush()
    }

    /// Sends a command answered by one OK or ERR packet.
    pub fn try_command(&mut self, payload: &[u8]) -> io::Result<Reply> {
        self.send(payload)?;
        let p = self.io.read_packet()?;
        Ok(match p.first() {
            Some(0x00) => {
                let (affected, last_insert_id, status) = parse_ok(&p);
                Reply::Ok {
                    affected,
                    last_insert_id,
                    status,
                }
            }
            Some(0xFF) => err_reply(&p),
            _ => panic!("unexpected reply {p:?}"),
        })
    }

    pub fn raw_command(&mut self, payload: &[u8]) -> Reply {
        self.try_command(payload).expect("command I/O")
    }

    pub fn ping(&mut self) -> Reply {
        self.raw_command(&[0x0E])
    }

    pub fn init_db(&mut self, name: &str) -> Reply {
        let mut p = vec![0x02];
        p.extend_from_slice(name.as_bytes());
        self.raw_command(&p)
    }

    pub fn reset(&mut self) -> Reply {
        self.raw_command(&[0x1F])
    }

    /// `COM_SET_OPTION` (0 = multi-statements on, 1 = off), answered by an
    /// EOF packet (an OK with header 0xFE under DEPRECATE_EOF) or an ERR.
    pub fn set_option(&mut self, option: u16) -> Reply {
        let mut p = vec![0x1B];
        p.extend_from_slice(&option.to_le_bytes());
        self.send(&p).expect("command I/O");
        let r = self.io.read_packet().expect("command I/O");
        match r.first() {
            Some(0xFF) => err_reply(&r),
            Some(0xFE) if self.is_end(&r) => {
                let status = if self.caps & CLIENT_DEPRECATE_EOF != 0 {
                    parse_ok(&r).2
                } else {
                    u16::from_le_bytes([r[3], r[4]])
                };
                Reply::Ok {
                    affected: 0,
                    last_insert_id: 0,
                    status,
                }
            }
            _ => panic!("unexpected reply {r:?}"),
        }
    }

    pub fn quit(mut self) {
        let _ = self.send(&[0x01]);
    }

    /// Sends `COM_QUERY` without reading the reply (the connection is then
    /// usually dropped, as a client that dies mid-statement).
    pub fn send_query(&mut self, sql: &[u8]) {
        let mut p = vec![0x03];
        p.extend_from_slice(sql);
        self.send(&p).expect("query I/O");
    }

    /// Sends `COM_QUERY` and reads every result until one without MORE_RESULTS_EXISTS.
    pub fn query(&mut self, sql: &[u8]) -> Vec<Reply> {
        self.try_query(sql).expect("query I/O")
    }

    pub fn try_query(&mut self, sql: &[u8]) -> io::Result<Vec<Reply>> {
        let mut p = vec![0x03];
        p.extend_from_slice(sql);
        self.send(&p)?;
        let mut out = Vec::new();
        loop {
            let reply = self.read_result()?;
            let more = match &reply {
                Reply::Ok { status, .. } | Reply::Rows { status, .. } => {
                    status & SERVER_MORE_RESULTS_EXISTS != 0
                }
                Reply::Err { .. } => false,
            };
            out.push(reply);
            if !more {
                return Ok(out);
            }
        }
    }

    fn is_end(&self, p: &[u8]) -> bool {
        p.first() == Some(&0xFE)
            && if self.caps & CLIENT_DEPRECATE_EOF != 0 {
                p.len() < 0xFF_FFFF
            } else {
                p.len() < 9
            }
    }

    fn read_result(&mut self) -> io::Result<Reply> {
        let p = self.io.read_packet()?;
        match p.first() {
            Some(0x00) => {
                let (affected, last_insert_id, status) = parse_ok(&p);
                return Ok(Reply::Ok {
                    affected,
                    last_insert_id,
                    status,
                });
            }
            Some(0xFF) => return Ok(err_reply(&p)),
            _ => {}
        }
        let mut pos = 0;
        let n = read_lenenc_int(&p, &mut pos).map_err(proto_err)?;
        let mut columns = Vec::new();
        for _ in 0..n {
            let c = self.io.read_packet()?;
            let mut pos = 0;
            let mut name = String::new();
            for i in 0..6 {
                let s = read_lenenc_bytes(&c, &mut pos).map_err(proto_err)?;
                if i == 4 {
                    name = String::from_utf8_lossy(s).into_owned();
                }
            }
            pos += 1 + 2 + 4; // 0x0C, charset, length
            let ty = c[pos];
            let flags = u16::from_le_bytes([c[pos + 1], c[pos + 2]]);
            columns.push((name, ty, flags));
        }
        let deprecate_eof = self.caps & CLIENT_DEPRECATE_EOF != 0;
        if !deprecate_eof {
            let eof = self.io.read_packet()?;
            assert!(self.is_end(&eof), "EOF after column definitions");
        }
        let mut rows = Vec::new();
        loop {
            let r = self.io.read_packet()?;
            if self.is_end(&r) {
                let status = if deprecate_eof {
                    parse_ok(&r).2
                } else {
                    u16::from_le_bytes([r[3], r[4]])
                };
                return Ok(Reply::Rows {
                    columns,
                    rows,
                    status,
                });
            }
            if r.first() == Some(&0xFF) {
                return Ok(err_reply(&r));
            }
            let mut pos = 0;
            let mut row = Vec::new();
            while pos < r.len() {
                if r[pos] == 0xFB {
                    pos += 1;
                    row.push(None);
                } else {
                    let s = read_lenenc_bytes(&r, &mut pos).map_err(proto_err)?;
                    row.push(Some(String::from_utf8_lossy(s).into_owned()));
                }
            }
            rows.push(row);
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp directory holding the served databases; removed on drop.
pub struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    pub fn path(&self) -> &std::path::Path {
        &self.dir
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A temp directory holding the served database; removed on drop.
pub struct TestDb {
    _dir: TestDir,
    name: String,
}

impl TestDb {
    /// The database name (the file stem).
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn fresh_dir() -> TestDir {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("rustql-server-test-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TestDir { dir }
}

/// Starts a server on 127.0.0.1:0 over a fresh database.
pub fn start_server(cfg: Config) -> (SocketAddr, TestDb) {
    start_server_with(cfg, |_| {})
}

/// As `start_server`, running `setup` on the database before serving
/// (`shop`, the starting database).
pub fn start_server_with(
    cfg: Config,
    setup: impl FnOnce(&Database) + Send + 'static,
) -> (SocketAddr, TestDb) {
    let dir = fresh_dir();
    let name = "shop".to_string();
    let db = Database::open(&dir.path().join("shop.db")).unwrap();
    setup(&db);
    db.close().unwrap();
    let instance = Instance::open(dir.path(), Some("shop"), StorageOptions::default()).unwrap();
    let addr = serve_instance(instance, cfg);
    (addr, TestDb { _dir: dir, name })
}

/// Starts a server over an empty data folder with no starting database.
pub fn start_datadir_server(cfg: Config) -> (SocketAddr, TestDir) {
    let dir = fresh_dir();
    let instance = Instance::open(dir.path(), None, StorageOptions::default()).unwrap();
    let addr = serve_instance(instance, cfg);
    (addr, dir)
}

fn serve_instance(instance: std::sync::Arc<Instance>, cfg: Config) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let _ = rustql_server::serve(instance, listener, &cfg);
    });
    addr
}

/// A server that can be stopped: its accept thread and connection threads.
struct Running {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    accept: std::thread::JoinHandle<Vec<std::thread::JoinHandle<()>>>,
}

/// A data folder served with accounts enabled. `stop` shuts the server down
/// and drops its instance, so `serve` can open the folder again, as a
/// restart does.
pub struct AccountsServer {
    dir: TestDir,
    running: std::sync::Mutex<Option<Running>>,
}

impl AccountsServer {
    /// A fresh, empty folder, not yet served.
    pub fn new() -> AccountsServer {
        AccountsServer {
            dir: fresh_dir(),
            running: std::sync::Mutex::new(None),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// Opens the folder (with `starting` as the starting database), enables
    /// accounts with `root_password` and serves.
    pub fn serve(&self, starting: Option<&str>, root_password: Option<&str>) -> SocketAddr {
        let mut running = self.running.lock().unwrap();
        assert!(running.is_none(), "stop the running server first");
        let instance =
            Instance::open(self.dir.path(), starting, StorageOptions::default()).unwrap();
        instance.enable_accounts(root_password).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let cfg = Arc::new(Config::default());
        let accept = std::thread::spawn(move || {
            let mut conns = Vec::new();
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (instance, cfg) = (Arc::clone(&instance), Arc::clone(&cfg));
                conns.push(std::thread::spawn(move || {
                    let _ = rustql_server::conn::handle(instance, stream, &cfg);
                }));
            }
            // `instance` drops here; the connections hold the other handles.
            conns
        });
        *running = Some(Running { stop, addr, accept });
        addr
    }

    /// Stops accepting, waits for every connection to end (drop the clients
    /// first) and so for the instance to drop.
    pub fn stop(&self) {
        let Some(r) = self.running.lock().unwrap().take() else {
            return;
        };
        r.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(r.addr); // wakes `accept`
        for c in r.accept.join().unwrap() {
            c.join().unwrap();
        }
    }
}

/// Starts a server over a fresh folder with accounts enabled (root's
/// password `pw`) and no starting database.
pub fn start_accounts_server() -> (SocketAddr, AccountsServer) {
    let s = AccountsServer::new();
    let addr = s.serve(None, Some("pw"));
    (addr, s)
}

/// Connects as `user` with default options.
pub fn login(addr: SocketAddr, user: &str, password: &str, db: Option<&str>) -> Client {
    Client::connect(addr, user, password, db, ClientOpts::default()).expect("login")
}

/// The single text cell of a one-row result.
pub fn cell(replies: &[Reply]) -> Option<String> {
    match &replies[0] {
        Reply::Rows { rows, .. } => rows[0][0].clone(),
        other => panic!("expected rows, got {other:?}"),
    }
}
