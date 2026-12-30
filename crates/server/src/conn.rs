//! One client connection: handshake, authentication, then the command loop.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustql_engine::grants::Grants;
use rustql_engine::password::native_matches_hash;
use rustql_engine::{
    BatchOutcome, ColumnType, Connection, DataType, Error, Instance, QueryResult,
    is_single_statement,
};
use rustql_sql::{ParseError, parse_first};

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

/// How long the handshake and authentication may take in all (MySQL's
/// `connect_timeout`).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest packet a client may send before it has logged in.
pub const HANDSHAKE_MAX_PACKET: usize = 64 << 10;

/// How long one write may block on a client that does not read
/// (`@@net_write_timeout`).
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

const COM_QUIT: u8 = 0x01;
const COM_INIT_DB: u8 = 0x02;
const COM_QUERY: u8 = 0x03;
const COM_PING: u8 = 0x0E;
const COM_SET_OPTION: u8 = 0x1B;
const COM_RESET_CONNECTION: u8 = 0x1F;

/// An engine error as an ERR packet: its code, SQLSTATE and message
/// (`Error`'s Display without the `ERROR nnnn: ` prefix).
pub fn error_packet(e: &Error) -> Vec<u8> {
    let text = e.to_string();
    let prefix = format!("ERROR {}: ", e.code());
    let msg = text.strip_prefix(&prefix).unwrap_or(&text);
    err_packet(e.code(), e.sqlstate(), msg)
}

/// The status flags for an OK or EOF packet, from the connection's state.
pub fn status_flags(conn: &Connection) -> u16 {
    let mut s = 0;
    if conn.autocommit() {
        s |= SERVER_STATUS_AUTOCOMMIT;
    }
    if conn.in_transaction() {
        s |= SERVER_STATUS_IN_TRANS;
    }
    s
}

/// The databases whose broken message has been logged.
static BROKEN_LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Logs, once per database name, that a database is broken if it is (a
/// failed commit or rollback: every later statement fails until a restart).
fn note_broken(conn: &Connection) {
    if let Some(name) = conn.is_database_broken() {
        let mut logged = BROKEN_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        if logged.get_or_insert_with(HashSet::new).insert(name.clone()) {
            eprintln!("database '{name}' is broken; restart the server to recover");
        }
    }
}

/// Runs `f`, turning a panic into `Err(())` so a bug in one statement
/// cannot take the server down.
fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, ()> {
    panic::catch_unwind(AssertUnwindSafe(f)).map_err(|_| ())
}

/// ERROR 1300 for a query that is not UTF-8: the bytes from the first bad
/// one (at most 16), non-printable ones as `\xHH`.
fn invalid_utf8(bytes: &[u8], valid_up_to: usize) -> Error {
    let bad = &bytes[valid_up_to..];
    let mut shown = String::new();
    for &b in bad.iter().take(16) {
        if b.is_ascii_graphic() || b == b' ' {
            shown.push(b as char);
        } else {
            shown.push_str(&format!("\\x{b:02X}"));
        }
    }
    if bad.len() > 16 {
        shown.push_str("...");
    }
    Error::sql(1300, format!("Invalid utf8mb4 character string: '{shown}'"))
}

/// ERROR 1064 for more than one statement from a client without
/// CLIENT_MULTI_STATEMENTS, quoting the text after the first statement.
fn multi_statement_refused(sql: &str) -> Error {
    let end = match parse_first(sql, 0) {
        Ok(Some((_, end))) => end,
        _ => 0,
    };
    let rest = &sql[end..];
    let offset = end + (rest.len() - rest.trim_start().len());
    let before = &sql[..offset];
    let line = before.matches('\n').count() as u32 + 1;
    let col = before.rsplit('\n').next().unwrap_or("").chars().count() as u32 + 1;
    Error::Parse(ParseError::near(sql, offset, line, col))
}

/// The column type used if the engine gave none (it always should).
fn fallback_type() -> ColumnType {
    ColumnType {
        ty: Some(DataType::Text),
        not_null: false,
        primary_key: false,
        auto_increment: false,
    }
}

/// Applies the configured `@@wait_timeout` to `conn` (a new or a reset one).
fn apply_wait_timeout(conn: &mut Connection, cfg: &Config) {
    let secs = cfg.wait_timeout.as_secs().max(1);
    if conn.wait_timeout() != secs {
        // Cannot fail: `secs` is at least 1.
        let _ = conn.execute_batch(&format!("SET wait_timeout = {secs}"));
    }
}

/// A new connection whose `@@wait_timeout` is the configured one.
fn new_connection(instance: Arc<Instance>, cfg: &Config) -> Connection {
    let mut conn = Connection::new(instance);
    apply_wait_timeout(&mut conn, cfg);
    conn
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
fn read_or_close<S: Read + Write>(io: &mut PacketIo<S>) -> io::Result<Option<Vec<u8>>> {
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

/// The stream during the handshake: each read may only wait until `until`
/// (the socket's read timeout is shrunk to what is left before every read),
/// so a client trickling bytes cannot stretch the handshake past its
/// deadline. Once it has passed, reads fail with `TimedOut`.
struct Deadline<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "handshake deadline passed",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// A connection after login.
struct Conn<'db> {
    cfg: &'db Config,
    io: PacketIo<TcpStream>,
    conn: Connection,
    /// The negotiated capabilities (client's & `SERVER_CAPS`).
    caps: u32,
}

/// Serves one client until it quits, disconnects or idles out. `Err` is an
/// I/O or protocol error worth logging; a timeout (reading or writing) or a
/// client that went away ends the connection quietly, and the dropped
/// connection rolls back.
pub fn handle(instance: Arc<Instance>, stream: TcpStream, cfg: &Config) -> io::Result<()> {
    match serve_client(instance, stream, cfg) {
        Err(e) if is_quiet_end(&e) => Ok(()),
        r => r,
    }
}

fn serve_client(instance: Arc<Instance>, stream: TcpStream, cfg: &Config) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let peer = stream.peer_addr()?.ip();
    let grants = instance.grants();
    let mut connection = new_connection(instance, cfg);
    let Some(caps) = login(&stream, &mut connection, peer, cfg, grants.as_deref())? else {
        return Ok(());
    };
    let mut io = PacketIo::new(stream);
    io.set_max_packet(MAX_ALLOWED_PACKET);
    let mut conn = Conn {
        cfg,
        io,
        conn: connection,
        caps,
    };
    conn.command_loop()
}

/// The handshake and authentication, within `CONNECT_TIMEOUT` in all and
/// with packets of at most `HANDSHAKE_MAX_PACKET`: the negotiated
/// capabilities once the client is logged in (and has its OK), `None` if
/// it was refused or went away.
fn login(
    stream: &TcpStream,
    conn: &mut Connection,
    peer: std::net::IpAddr,
    cfg: &Config,
    conn_grants: Option<&Grants>,
) -> io::Result<Option<u32>> {
    let mut io = PacketIo::new(Deadline {
        stream,
        until: Instant::now() + CONNECT_TIMEOUT,
    });
    io.set_max_packet(HANDSHAKE_MAX_PACKET);

    let mut salt = scramble();
    io.write_packet(&handshake_v10(conn.id() as u32, &salt, SERVER_CAPS))?;
    io.flush()?;
    let Some(p) = read_or_close(&mut io)? else {
        return Ok(None);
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
            return Ok(None);
        };
        auth = answer;
    }
    let using = if auth.is_empty() { "NO" } else { "YES" };
    let deny = |io: &mut PacketIo<Deadline<'_>>, host: &str| -> io::Result<Option<u32>> {
        let msg = format!(
            "Access denied for user '{}'@'{host}' (using password: {using})",
            resp.user
        );
        io.write_packet(&err_packet(1045, "28000", &msg))?;
        io.flush()?;
        Ok(None)
    };
    if let Some(g) = conn_grants {
        let peer = peer.to_canonical();
        let loopback = is_loopback(peer);
        let host = if loopback {
            "localhost".to_string()
        } else {
            peer.to_string()
        };
        match g.login(&resp.user, loopback) {
            Some(row) if native_matches_hash(&row.auth, &salt, &auth) => {
                conn.login(row.key.clone(), &host);
            }
            _ => return deny(&mut io, &host),
        }
    } else {
        let password = cfg.password.as_deref().unwrap_or("");
        if resp.user != "root" || !native_password_matches(password, &salt, &auth) {
            return deny(&mut io, &peer.to_string());
        }
    }
    if let Some(name) = resp.database.as_deref().filter(|n| !n.is_empty())
        && let Err(e) = conn.select_db(name)
    {
        io.write_packet(&error_packet(&e))?;
        io.flush()?;
        return Ok(None);
    }
    if resp.database.as_deref().is_none_or(str::is_empty) {
        conn.leave_database_if_denied();
    }
    io.write_packet(&ok_packet(0, 0, status_flags(conn), false))?;
    io.flush()?;
    Ok(Some(resp.caps & SERVER_CAPS))
}

impl Conn<'_> {
    fn ok(&mut self) -> io::Result<()> {
        let status = status_flags(&self.conn);
        self.io.write_packet(&ok_packet(0, 0, status, false))
    }

    fn command_loop(&mut self) -> io::Result<()> {
        let mut timeout = self.cfg.wait_timeout;
        let mut seen_wait = self.conn.wait_timeout();
        loop {
            self.io.get_mut().set_read_timeout(Some(timeout))?;
            self.io.reset_seq();
            let Some(p) = read_or_close(&mut self.io)? else {
                return Ok(());
            };
            let outcome = guarded(|| self.command(&p));
            // Right after the statement that broke it, not one later.
            note_broken(&self.conn);
            match outcome {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return Ok(()),
                Ok(Err(e)) => return Err(e),
                Err(()) => {
                    // The panic message is already on stderr; the connection
                    // (dropped with the connection) rolls back.
                    let _ = self
                        .io
                        .write_packet(&err_packet(1105, "HY000", "Unknown error"));
                    let _ = self.io.flush();
                    return Ok(());
                }
            }
            self.io.flush()?;
            // `SET wait_timeout` (or a reset) takes effect from the next command.
            let wait = self.conn.wait_timeout();
            if wait != seen_wait {
                seen_wait = wait;
                timeout = Duration::from_secs(wait);
            }
        }
    }

    /// Runs one command and writes its answer; `Ok(false)` ends the connection.
    fn command(&mut self, p: &[u8]) -> io::Result<bool> {
        match p.first() {
            Some(&COM_QUIT) => return Ok(false),
            Some(&COM_PING) => self.ok()?,
            Some(&COM_INIT_DB) => {
                let name = String::from_utf8_lossy(&p[1..]);
                match self.conn.select_db(&name) {
                    Ok(()) => self.ok()?,
                    Err(e) => self.io.write_packet(&error_packet(&e))?,
                }
            }
            Some(&COM_QUERY) => self.query(&p[1..])?,
            Some(&COM_SET_OPTION) => self.set_option(&p[1..])?,
            Some(&COM_RESET_CONNECTION) => {
                // The selected database survives a reset, as in MySQL; the
                // open transaction rolls back.
                self.conn.reset();
                apply_wait_timeout(&mut self.conn, self.cfg);
                self.ok()?;
            }
            _ => {
                let e = err_packet(1047, "08S01", "Unknown command");
                self.io.write_packet(&e)?;
            }
        }
        Ok(true)
    }

    /// `COM_SET_OPTION`: 0 turns multi-statements on, 1 off (PHP's
    /// `mysqli::multi_query` sends it). Answered with an EOF packet, as MySQL
    /// does; anything else is ERROR 1047.
    fn set_option(&mut self, payload: &[u8]) -> io::Result<()> {
        match payload {
            [0, 0] => self.caps |= CLIENT_MULTI_STATEMENTS,
            [1, 0] => self.caps &= !CLIENT_MULTI_STATEMENTS,
            _ => {
                let e = err_packet(1047, "08S01", "Unknown command");
                return self.io.write_packet(&e);
            }
        }
        let status = status_flags(&self.conn);
        if self.caps & CLIENT_DEPRECATE_EOF != 0 {
            self.io.write_packet(&ok_packet(0, 0, status, true))
        } else {
            self.io.write_packet(&eof_packet(status))
        }
    }

    /// `COM_QUERY`: runs the statements and writes one result per statement
    /// that ran, then the error that stopped them, if any.
    fn query(&mut self, payload: &[u8]) -> io::Result<()> {
        let sql = match std::str::from_utf8(payload) {
            Ok(sql) => sql,
            Err(e) => {
                let e = invalid_utf8(payload, e.valid_up_to());
                return self.io.write_packet(&error_packet(&e));
            }
        };
        if self.caps & CLIENT_MULTI_STATEMENTS == 0 && !is_single_statement(sql) {
            return self
                .io
                .write_packet(&error_packet(&multi_statement_refused(sql)));
        }
        let BatchOutcome { results, error } = self.conn.execute_batch(sql);
        let status = status_flags(&self.conn);
        let n = results.len();
        for (i, r) in results.into_iter().enumerate() {
            let more = i + 1 < n || error.is_some();
            let status = if more {
                status | SERVER_MORE_RESULTS_EXISTS
            } else {
                status
            };
            match r.result {
                QueryResult::Affected { rows } => {
                    self.io
                        .write_packet(&ok_packet(rows, r.last_insert_id, status, false))?;
                }
                QueryResult::Rows { columns, rows } => {
                    self.result_set(&columns, &r.types, &rows, status)?;
                }
            }
        }
        if let Some(e) = error {
            self.io.write_packet(&error_packet(&e))?;
        }
        Ok(())
    }

    /// A text-protocol result set: column count, definitions, rows, end marker.
    fn result_set(
        &mut self,
        columns: &[String],
        types: &[ColumnType],
        rows: &[Vec<rustql_engine::Value>],
        status: u16,
    ) -> io::Result<()> {
        let deprecate_eof = self.caps & CLIENT_DEPRECATE_EOF != 0;
        let mut count = Vec::new();
        write_lenenc_int(&mut count, columns.len() as u64);
        self.io.write_packet(&count)?;
        let fallback = fallback_type();
        for (i, name) in columns.iter().enumerate() {
            let ty = types.get(i).unwrap_or(&fallback);
            self.io.write_packet(&column_def(name, ty))?;
        }
        if !deprecate_eof {
            self.io.write_packet(&eof_packet(status))?;
        }
        for row in rows {
            self.io.write_packet(&text_row(row))?;
        }
        if deprecate_eof {
            self.io.write_packet(&ok_packet(0, 0, status, true))
        } else {
            self.io.write_packet(&eof_packet(status))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_turns_panic_into_err() {
        assert_eq!(guarded(|| 7), Ok(7));
        let r: Result<u8, ()> = guarded(|| panic!("boom in a statement"));
        assert_eq!(r, Err(()));
    }

    /// A client trickling a byte every 50 ms cannot stretch a 300 ms
    /// deadline: the reads time out once it has passed.
    #[test]
    fn deadline_bounds_a_trickling_peer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            for _ in 0..40 {
                if c.write_all(&[1]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let start = Instant::now();
        let mut r = Deadline {
            stream: &stream,
            until: start + Duration::from_millis(300),
        };
        let mut got = 0;
        let e = loop {
            let mut b = [0u8; 16];
            match r.read(&mut b) {
                Ok(0) => panic!("the peer closed before the deadline"),
                Ok(n) => got += n,
                Err(e) => break e,
            }
        };
        assert!(is_timeout(&e), "{e:?}");
        assert!(got > 0);
        // A guard against a read that ignores its deadline, not a speed check.
        assert!(start.elapsed() < Duration::from_secs(10));
        drop(stream);
        writer.join().unwrap();
    }

    #[test]
    fn invalid_utf8_message() {
        let e = invalid_utf8(b"SELECT 'caf\xE9 \x01'", 11);
        assert_eq!(e.code(), 1300);
        assert_eq!(
            e.to_string(),
            "ERROR 1300: Invalid utf8mb4 character string: '\\xE9 \\x01''"
        );
    }

    #[test]
    fn multi_statement_refusal_quotes_the_rest() {
        let e = multi_statement_refused("SELECT 1;\n  SELECT 2");
        assert_eq!(e.code(), 1064);
        let msg = e.to_string();
        assert!(msg.contains("near 'SELECT 2' at line 2"), "{msg}");
    }
}

/// Whether a peer is this machine; an IPv4-mapped address (a dual-stack
/// socket's `::ffff:127.0.0.1`) counts by its IPv4 form.
fn is_loopback(peer: std::net::IpAddr) -> bool {
    peer.to_canonical().is_loopback()
}

#[cfg(test)]
mod loopback_tests {
    use super::is_loopback;

    #[test]
    fn mapped_loopback_counts() {
        for ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(is_loopback(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.1", "::ffff:10.0.0.1"] {
            assert!(!is_loopback(ip.parse().unwrap()), "{ip}");
        }
    }
}
