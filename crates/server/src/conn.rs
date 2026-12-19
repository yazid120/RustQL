//! One client connection: handshake, authentication, then the command loop.

use std::io;
use std::net::TcpStream;
use std::time::Duration;

use rustql_engine::{Database, Error, Session};

use crate::Config;
use crate::auth::{native_password_matches, scramble};
use crate::packet::{PacketIo, is_packet_too_big};
use crate::proto::*;

/// `@@max_allowed_packet`: the largest packet a client may send.
pub const MAX_ALLOWED_PACKET: usize = 64 << 20;

/// The capabilities the server offers; anything else a client asks for is masked off.
pub const SERVER_CAPS: u32 = CLIENT_LONG_PASSWORD
    | CLIENT_FOUND_ROWS
    | CLIENT_LONG_FLAG
    | CLIENT_CONNECT_WITH_DB
    | CLIENT_PROTOCOL_41
    | CLIENT_TRANSACTIONS
    | CLIENT_SECURE_CONNECTION
    | CLIENT_MULTI_STATEMENTS
    | CLIENT_MULTI_RESULTS
    | CLIENT_PLUGIN_AUTH
    | CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA
    | CLIENT_CONNECT_ATTRS
    | CLIENT_DEPRECATE_EOF;

const COM_QUIT: u8 = 0x01;
const COM_INIT_DB: u8 = 0x02;
const COM_PING: u8 = 0x0E;
const COM_RESET_CONNECTION: u8 = 0x1F;

/// An engine error as an ERR packet: its code, SQLSTATE and message
/// (`Error`'s Display without the `ERROR nnnn: ` prefix).
pub fn error_packet(e: &Error) -> Vec<u8> {
    let text = e.to_string();
    let prefix = format!("ERROR {}: ", e.code());
    let msg = text.strip_prefix(&prefix).unwrap_or(&text);
    err_packet(e.code(), e.sqlstate(), msg)
}

/// The status flags for an OK or EOF packet, from the session's state.
pub fn status_flags(session: &Session<'_>) -> u16 {
    let mut s = 0;
    if session.autocommit() {
        s |= SERVER_STATUS_AUTOCOMMIT;
    }
    if session.in_transaction() {
        s |= SERVER_STATUS_IN_TRANS;
    }
    s
}

/// A new session whose `@@wait_timeout` is the configured one.
fn new_session<'db>(db: &'db Database, cfg: &Config) -> Session<'db> {
    let mut session = db.session();
    let secs = cfg.wait_timeout.as_secs().max(1);
    if session.wait_timeout() != secs {
        // Cannot fail: `secs` is at least 1.
        let _ = session.execute(&format!("SET wait_timeout = {secs}"));
    }
    session
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The end of a connection that needs no log line: the client went away
/// or idled past `wait_timeout`.
fn is_quiet_end(e: &io::Error) -> bool {
    is_timeout(e)
        || matches!(
            e.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
        )
}

/// Reads one packet; a packet over `max_allowed_packet` is answered with
/// ERROR 1153 and ends the connection (`Ok(None)`), as does a quiet end.
fn read_or_close(io: &mut PacketIo<TcpStream>) -> io::Result<Option<Vec<u8>>> {
    match io.read_packet() {
        Ok(p) => Ok(Some(p)),
        Err(e) if is_packet_too_big(&e) => {
            let msg = "Got a packet bigger than 'max_allowed_packet' bytes";
            io.write_packet(&err_packet(1153, "08S01", msg))?;
            io.flush()?;
            Ok(None)
        }
        Err(e) if is_quiet_end(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A connection after login.
struct Conn<'db> {
    db: &'db Database,
    cfg: &'db Config,
    io: PacketIo<TcpStream>,
    session: Session<'db>,
    /// The negotiated capabilities (client's & `SERVER_CAPS`).
    #[allow(dead_code)] // read by COM_QUERY (multi-statements, DEPRECATE_EOF)
    caps: u32,
}

/// Serves one client until it quits, disconnects or idles out. `Err` is an
/// I/O or protocol error worth logging.
pub fn handle(db: &Database, stream: TcpStream, cfg: &Config) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let peer = stream.peer_addr()?.ip();
    // Bound the handshake too, so a silent client cannot hold a thread forever.
    stream.set_read_timeout(Some(cfg.wait_timeout))?;
    let mut io = PacketIo::new(stream);
    io.set_max_packet(MAX_ALLOWED_PACKET);
    let mut session = new_session(db, cfg);

    let mut salt = scramble();
    io.write_packet(&handshake_v10(session.id() as u32, &salt, SERVER_CAPS))?;
    io.flush()?;
    let Some(p) = read_or_close(&mut io)? else {
        return Ok(());
    };
    let resp = match parse_handshake_response(&p) {
        Ok(r) => r,
        Err(e) => {
            io.write_packet(&err_packet(1043, "08S01", "Bad handshake"))?;
            io.flush()?;
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
    };
    let mut auth = resp.auth;
    if resp.plugin.as_deref().is_some_and(|p| p != AUTH_PLUGIN) {
        salt = scramble();
        io.write_packet(&auth_switch_request(&salt))?;
        io.flush()?;
        let Some(answer) = read_or_close(&mut io)? else {
            return Ok(());
        };
        auth = answer;
    }
    let password = cfg.password.as_deref().unwrap_or("");
    if resp.user != "root" || !native_password_matches(password, &salt, &auth) {
        let using = if auth.is_empty() { "NO" } else { "YES" };
        let msg = format!(
            "Access denied for user '{}'@'{peer}' (using password: {using})",
            resp.user
        );
        io.write_packet(&err_packet(1045, "28000", &msg))?;
        return io.flush();
    }
    if let Some(name) = resp.database.as_deref().filter(|n| !n.is_empty())
        && let Err(e) = session.select_db(name)
    {
        io.write_packet(&error_packet(&e))?;
        return io.flush();
    }
    io.write_packet(&ok_packet(0, 0, status_flags(&session), false))?;
    io.flush()?;

    let mut conn = Conn {
        db,
        cfg,
        io,
        session,
        caps: resp.caps & SERVER_CAPS,
    };
    conn.command_loop()
}

impl Conn<'_> {
    fn ok(&mut self) -> io::Result<()> {
        let status = status_flags(&self.session);
        self.io.write_packet(&ok_packet(0, 0, status, false))
    }

    fn command_loop(&mut self) -> io::Result<()> {
        let mut timeout = self.cfg.wait_timeout;
        let mut seen_wait = self.session.wait_timeout();
        loop {
            self.io.get_mut().set_read_timeout(Some(timeout))?;
            self.io.reset_seq();
            let Some(p) = read_or_close(&mut self.io)? else {
                return Ok(());
            };
            match p.first() {
                Some(&COM_QUIT) => return Ok(()),
                Some(&COM_PING) => self.ok()?,
                Some(&COM_INIT_DB) => {
                    let name = String::from_utf8_lossy(&p[1..]);
                    match self.session.select_db(&name) {
                        Ok(()) => self.ok()?,
                        Err(e) => self.io.write_packet(&error_packet(&e))?,
                    }
                }
                Some(&COM_RESET_CONNECTION) => {
                    // Replacing the session drops the old one, which rolls back.
                    self.session = new_session(self.db, self.cfg);
                    timeout = self.cfg.wait_timeout;
                    seen_wait = self.session.wait_timeout();
                    self.ok()?;
                }
                _ => {
                    let e = err_packet(1047, "08S01", "Unknown command");
                    self.io.write_packet(&e)?;
                }
            }
            self.io.flush()?;
            // `SET wait_timeout` takes effect from the next command.
            let wait = self.session.wait_timeout();
            if wait != seen_wait {
                seen_wait = wait;
                timeout = Duration::from_secs(wait);
            }
        }
    }
}
