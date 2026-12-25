//! A minimal MySQL protocol client: handshake v10, `mysql_native_password`
//! (also when asked for it by an AuthSwitchRequest), `COM_QUERY` with text
//! result sets, OK and ERR packets.

use std::io;
use std::net::TcpStream;

use rustql_server::auth::native_password_response;
use rustql_server::packet::PacketIo;
use rustql_server::proto::{
    CHARSET_UTF8MB4, CLIENT_DEPRECATE_EOF, CLIENT_LONG_PASSWORD, CLIENT_MULTI_RESULTS,
    CLIENT_PLUGIN_AUTH, CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA, CLIENT_PROTOCOL_41,
    CLIENT_SECURE_CONNECTION, CLIENT_TRANSACTIONS, SERVER_MORE_RESULTS_EXISTS, read_lenenc_bytes,
    read_lenenc_int, write_lenenc_str,
};

const NATIVE_PASSWORD: &str = "mysql_native_password";
const COM_QUIT: u8 = 0x01;
const COM_QUERY: u8 = 0x03;

/// What one `COM_QUERY` returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryOutcome {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
    },
    Ok {
        affected: u64,
    },
    Err {
        code: u16,
        message: String,
    },
}

/// A logged-in connection.
pub struct Client {
    io: PacketIo<TcpStream>,
    /// The capabilities both sides have.
    caps: u32,
}

fn bad_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Connects to `addr` (`host:port`) and logs in as `user`. A refused login
/// is an `io::Error` carrying the server's message.
pub fn connect(addr: &str, user: &str, password: &str) -> io::Result<Client> {
    let stream = TcpStream::connect(addr)?;
    // PacketIo writes header and payload separately: without NODELAY, Nagle
    // plus delayed ACK adds ~40 ms to every command.
    stream.set_nodelay(true)?;
    let mut io = PacketIo::new(stream);
    let hs = io.read_packet()?;
    if hs.first() == Some(&0xFF) {
        return Err(refused(&hs));
    }
    let (scramble, server_caps) = parse_handshake(&hs)?;

    let caps = (CLIENT_LONG_PASSWORD
        | CLIENT_PROTOCOL_41
        | CLIENT_TRANSACTIONS
        | CLIENT_SECURE_CONNECTION
        | CLIENT_MULTI_RESULTS
        | CLIENT_PLUGIN_AUTH
        | CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA
        | CLIENT_DEPRECATE_EOF)
        & server_caps;
    let mut p = Vec::new();
    p.extend_from_slice(&caps.to_le_bytes());
    p.extend_from_slice(&(16u32 << 20).to_le_bytes()); // max packet
    p.push(CHARSET_UTF8MB4);
    p.extend_from_slice(&[0; 23]);
    p.extend_from_slice(user.as_bytes());
    p.push(0);
    write_lenenc_str(&mut p, &native_password_response(password, &scramble));
    p.extend_from_slice(NATIVE_PASSWORD.as_bytes());
    p.push(0);
    io.write_packet(&p)?;
    io.flush()?;

    let mut reply = io.read_packet()?;
    if reply.first() == Some(&0xFE) {
        // AuthSwitchRequest: plugin name, then a fresh 20-byte scramble.
        let mut pos = 1;
        let plugin = cstr(&reply, &mut pos)?;
        if plugin != NATIVE_PASSWORD {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "server asks for auth plugin '{plugin}'; this client speaks only \
                     {NATIVE_PASSWORD} (create the user IDENTIFIED WITH {NATIVE_PASSWORD})"
                ),
            ));
        }
        let fresh: [u8; 20] = reply
            .get(pos..pos + 20)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| bad_data("short AuthSwitchRequest"))?;
        io.write_packet(&native_password_response(password, &fresh))?;
        io.flush()?;
        reply = io.read_packet()?;
    }
    match reply.first() {
        Some(0x00) => Ok(Client { io, caps }),
        Some(0xFF) => Err(refused(&reply)),
        Some(b) => Err(bad_data(format!("unexpected login reply 0x{b:02X}"))),
        None => Err(bad_data("empty login reply")),
    }
}

/// The scramble and server capabilities of a handshake v10 packet.
fn parse_handshake(hs: &[u8]) -> io::Result<([u8; 20], u32)> {
    let short = || bad_data("short handshake");
    if hs.first() != Some(&10) {
        return Err(bad_data("not a handshake v10"));
    }
    let mut pos = 1;
    cstr(hs, &mut pos)?; // server version
    pos += 4; // connection id
    let mut scramble = [0u8; 20];
    scramble[..8].copy_from_slice(hs.get(pos..pos + 8).ok_or_else(short)?);
    pos += 8 + 1; // part 1, filler
    let lo = hs.get(pos..pos + 2).ok_or_else(short)?;
    let caps_lo = u32::from(u16::from_le_bytes([lo[0], lo[1]]));
    pos += 2 + 1 + 2; // caps low, charset, status
    let hi = hs.get(pos..pos + 2).ok_or_else(short)?;
    let caps_hi = u32::from(u16::from_le_bytes([hi[0], hi[1]]));
    pos += 2 + 1 + 10; // caps high, auth data length, reserved
    scramble[8..].copy_from_slice(hs.get(pos..pos + 12).ok_or_else(short)?);
    Ok((scramble, caps_lo | caps_hi << 16))
}

/// A NUL-terminated string at `pos`, advancing past the NUL.
fn cstr(p: &[u8], pos: &mut usize) -> io::Result<String> {
    let rest = p.get(*pos..).ok_or_else(|| bad_data("truncated packet"))?;
    let len = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| bad_data("unterminated string"))?;
    let s = String::from_utf8_lossy(&rest[..len]).into_owned();
    *pos += len + 1;
    Ok(s)
}

/// (code, message) of an ERR packet.
fn parse_err(p: &[u8]) -> (u16, String) {
    let code = match p.get(1..3) {
        Some(c) => u16::from_le_bytes([c[0], c[1]]),
        None => 0,
    };
    // Protocol 4.1: '#' and a 5-character SQLSTATE precede the message.
    let msg = if p.get(3) == Some(&b'#') {
        p.get(9..).unwrap_or(&[])
    } else {
        p.get(3..).unwrap_or(&[])
    };
    (code, String::from_utf8_lossy(msg).into_owned())
}

fn refused(p: &[u8]) -> io::Error {
    let (code, msg) = parse_err(p);
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("ERROR {code}: {msg}"),
    )
}

fn proto(e: rustql_server::proto::ProtoError) -> io::Error {
    bad_data(e.0)
}

impl Client {
    /// Runs one statement. A server error is `QueryOutcome::Err`, not an
    /// `io::Error`; further result sets (MORE_RESULTS_EXISTS) are read and dropped.
    pub fn query(&mut self, sql: &str) -> io::Result<QueryOutcome> {
        let mut p = Vec::with_capacity(sql.len() + 1);
        p.push(COM_QUERY);
        p.extend_from_slice(sql.as_bytes());
        self.io.reset_seq();
        self.io.write_packet(&p)?;
        self.io.flush()?;
        let (first, mut more) = self.read_result()?;
        while more {
            more = self.read_result()?.1;
        }
        Ok(first)
    }

    /// Whether `p` ends a result set (EOF, or OK with header 0xFE under DEPRECATE_EOF).
    fn is_end(&self, p: &[u8]) -> bool {
        p.first() == Some(&0xFE)
            && if self.caps & CLIENT_DEPRECATE_EOF != 0 {
                p.len() < 0xFF_FFFF
            } else {
                p.len() < 9
            }
    }

    /// Status flags of an end packet.
    fn end_status(&self, p: &[u8]) -> io::Result<u16> {
        if self.caps & CLIENT_DEPRECATE_EOF != 0 {
            Ok(ok_fields(p)?.1)
        } else {
            let s = p.get(3..5).ok_or_else(|| bad_data("short EOF"))?;
            Ok(u16::from_le_bytes([s[0], s[1]]))
        }
    }

    /// One result: the outcome and whether more results follow.
    fn read_result(&mut self) -> io::Result<(QueryOutcome, bool)> {
        let p = self.io.read_packet()?;
        match p.first() {
            Some(0x00) => {
                let (affected, status) = ok_fields(&p)?;
                let more = status & SERVER_MORE_RESULTS_EXISTS != 0;
                return Ok((QueryOutcome::Ok { affected }, more));
            }
            Some(0xFF) => {
                let (code, message) = parse_err(&p);
                return Ok((QueryOutcome::Err { code, message }, false));
            }
            Some(0xFB) => return Err(bad_data("LOCAL INFILE requests are not supported")),
            _ => {}
        }
        let mut pos = 0;
        let n = read_lenenc_int(&p, &mut pos).map_err(proto)?;
        let mut columns = Vec::new();
        for _ in 0..n {
            let c = self.io.read_packet()?;
            let mut pos = 0;
            let mut name = String::new();
            // catalog, schema, table, org_table, name, org_name
            for i in 0..6 {
                let s = read_lenenc_bytes(&c, &mut pos).map_err(proto)?;
                if i == 4 {
                    name = String::from_utf8_lossy(s).into_owned();
                }
            }
            columns.push(name);
        }
        if self.caps & CLIENT_DEPRECATE_EOF == 0 {
            let eof = self.io.read_packet()?;
            if !self.is_end(&eof) {
                return Err(bad_data("missing EOF after column definitions"));
            }
        }
        let mut rows = Vec::new();
        loop {
            let r = self.io.read_packet()?;
            if self.is_end(&r) {
                let more = self.end_status(&r)? & SERVER_MORE_RESULTS_EXISTS != 0;
                return Ok((QueryOutcome::Rows { columns, rows }, more));
            }
            if r.first() == Some(&0xFF) {
                let (code, message) = parse_err(&r);
                return Ok((QueryOutcome::Err { code, message }, false));
            }
            let mut pos = 0;
            let mut row = Vec::with_capacity(columns.len());
            while pos < r.len() {
                if r[pos] == 0xFB {
                    pos += 1;
                    row.push(None);
                } else {
                    let s = read_lenenc_bytes(&r, &mut pos).map_err(proto)?;
                    row.push(Some(String::from_utf8_lossy(s).into_owned()));
                }
            }
            rows.push(row);
        }
    }
}

impl Drop for Client {
    /// Says goodbye (`COM_QUIT`); errors are moot at this point.
    fn drop(&mut self) {
        self.io.reset_seq();
        if self.io.write_packet(&[COM_QUIT]).is_ok() {
            let _ = self.io.flush();
        }
    }
}

/// (affected rows, status flags) of an OK packet.
fn ok_fields(p: &[u8]) -> io::Result<(u64, u16)> {
    let mut pos = 1;
    let affected = read_lenenc_int(p, &mut pos).map_err(proto)?;
    read_lenenc_int(p, &mut pos).map_err(proto)?; // last insert id
    let s = p
        .get(pos..pos + 2)
        .ok_or_else(|| bad_data("short OK packet"))?;
    Ok((affected, u16::from_le_bytes([s[0], s[1]])))
}
