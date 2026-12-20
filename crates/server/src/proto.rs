//! MySQL protocol message codecs: handshake, OK/ERR/EOF, column definitions, text rows.

use std::fmt;

use rustql_engine::{ColumnType, DataType, Value};

pub const CLIENT_LONG_PASSWORD: u32 = 1;
pub const CLIENT_FOUND_ROWS: u32 = 2;
pub const CLIENT_LONG_FLAG: u32 = 4;
pub const CLIENT_CONNECT_WITH_DB: u32 = 8;
pub const CLIENT_SSL: u32 = 0x800;
pub const CLIENT_PROTOCOL_41: u32 = 0x200;
pub const CLIENT_TRANSACTIONS: u32 = 0x2000;
pub const CLIENT_SECURE_CONNECTION: u32 = 0x8000;
pub const CLIENT_MULTI_STATEMENTS: u32 = 0x10000;
pub const CLIENT_MULTI_RESULTS: u32 = 0x20000;
pub const CLIENT_PLUGIN_AUTH: u32 = 0x80000;
pub const CLIENT_CONNECT_ATTRS: u32 = 0x100000;
pub const CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA: u32 = 0x200000;
pub const CLIENT_DEPRECATE_EOF: u32 = 0x100_0000;

pub const SERVER_STATUS_IN_TRANS: u16 = 1;
pub const SERVER_STATUS_AUTOCOMMIT: u16 = 2;
pub const SERVER_MORE_RESULTS_EXISTS: u16 = 8;

pub const SERVER_VERSION: &str = "8.0.30-RustQL";
pub const AUTH_PLUGIN: &str = "mysql_native_password";
pub const CHARSET_UTF8MB4: u8 = 45;
const CHARSET_BINARY: u16 = 63;

const FLAG_NOT_NULL: u16 = 1;
const FLAG_PRI_KEY: u16 = 2;
const FLAG_BLOB: u16 = 16;
const FLAG_NUM: u16 = 32768;
const FLAG_BINARY: u16 = 128;
const FLAG_AUTO_INCREMENT: u16 = 512;

/// A malformed or unsupported client message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoError(pub String);

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtoError {}

fn err<T>(msg: &str) -> Result<T, ProtoError> {
    Err(ProtoError(msg.to_string()))
}

/// Append a length-encoded integer.
pub fn write_lenenc_int(buf: &mut Vec<u8>, v: u64) {
    match v {
        0..=250 => buf.push(v as u8),
        251..=0xFFFF => {
            buf.push(0xFC);
            buf.extend_from_slice(&(v as u16).to_le_bytes());
        }
        0x1_0000..=0xFF_FFFF => {
            buf.push(0xFD);
            buf.extend_from_slice(&(v as u32).to_le_bytes()[..3]);
        }
        _ => {
            buf.push(0xFE);
            buf.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// Append a length-encoded string.
pub fn write_lenenc_str(buf: &mut Vec<u8>, s: &[u8]) {
    write_lenenc_int(buf, s.len() as u64);
    buf.extend_from_slice(s);
}

fn take<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], ProtoError> {
    let end = pos.checked_add(n).filter(|&e| e <= buf.len());
    match end {
        Some(end) => {
            let s = &buf[*pos..end];
            *pos = end;
            Ok(s)
        }
        None => err("packet too short"),
    }
}

/// Read a length-encoded integer at `*pos`. The NULL marker 0xFB is an error here.
pub fn read_lenenc_int(buf: &[u8], pos: &mut usize) -> Result<u64, ProtoError> {
    let first = take(buf, pos, 1)?[0];
    Ok(match first {
        0..=250 => first as u64,
        0xFC => {
            let b = take(buf, pos, 2)?;
            u16::from_le_bytes([b[0], b[1]]) as u64
        }
        0xFD => {
            let b = take(buf, pos, 3)?;
            u32::from_le_bytes([b[0], b[1], b[2], 0]) as u64
        }
        0xFE => {
            let b = take(buf, pos, 8)?;
            u64::from_le_bytes(b.try_into().unwrap())
        }
        _ => return err("invalid length-encoded integer"),
    })
}

/// Read a length-encoded string at `*pos`.
pub fn read_lenenc_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8], ProtoError> {
    let n = read_lenenc_int(buf, pos)?;
    let n = usize::try_from(n).or_else(|_| err("string too long"))?;
    take(buf, pos, n)
}

fn read_cstr(buf: &[u8], pos: &mut usize) -> Result<String, ProtoError> {
    let rest = &buf[(*pos).min(buf.len())..];
    let Some(end) = rest.iter().position(|&b| b == 0) else {
        return err("unterminated string");
    };
    let s = String::from_utf8_lossy(&rest[..end]).into_owned();
    *pos += end + 1;
    Ok(s)
}

/// The initial handshake packet (protocol version 10).
pub fn handshake_v10(conn_id: u32, scramble: &[u8; 20], caps: u32) -> Vec<u8> {
    let mut p = vec![10];
    p.extend_from_slice(SERVER_VERSION.as_bytes());
    p.push(0);
    p.extend_from_slice(&conn_id.to_le_bytes());
    p.extend_from_slice(&scramble[..8]);
    p.push(0);
    p.extend_from_slice(&(caps as u16).to_le_bytes());
    p.push(CHARSET_UTF8MB4);
    p.extend_from_slice(&SERVER_STATUS_AUTOCOMMIT.to_le_bytes());
    p.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    p.push(21);
    p.extend_from_slice(&[0; 10]);
    p.extend_from_slice(&scramble[8..]);
    p.push(0);
    p.extend_from_slice(AUTH_PLUGIN.as_bytes());
    p.push(0);
    p
}

/// The client's reply to the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeResponse {
    pub caps: u32,
    pub max_packet: u32,
    pub charset: u8,
    pub user: String,
    pub auth: Vec<u8>,
    pub database: Option<String>,
    pub plugin: Option<String>,
}

/// Parse a HandshakeResponse41. Pre-4.1 clients and SSL requests are rejected.
pub fn parse_handshake_response(p: &[u8]) -> Result<HandshakeResponse, ProtoError> {
    let mut pos = 0;
    let head = take(p, &mut pos, 32)?;
    let caps = u32::from_le_bytes(head[0..4].try_into().unwrap());
    let max_packet = u32::from_le_bytes(head[4..8].try_into().unwrap());
    let charset = head[8];
    if caps & CLIENT_PROTOCOL_41 == 0 {
        return err("client does not support protocol 4.1");
    }
    if caps & CLIENT_SSL != 0 {
        return err("SSL is not supported");
    }
    let user = read_cstr(p, &mut pos)?;
    let auth = if caps & CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA != 0 {
        read_lenenc_bytes(p, &mut pos)?.to_vec()
    } else if caps & CLIENT_SECURE_CONNECTION != 0 {
        let n = take(p, &mut pos, 1)?[0] as usize;
        take(p, &mut pos, n)?.to_vec()
    } else {
        read_cstr(p, &mut pos)?.into_bytes()
    };
    let database = if caps & CLIENT_CONNECT_WITH_DB != 0 {
        Some(read_cstr(p, &mut pos)?)
    } else {
        None
    };
    let plugin = if caps & CLIENT_PLUGIN_AUTH != 0 {
        Some(read_cstr(p, &mut pos)?)
    } else {
        None
    };
    // Connect attributes (CLIENT_CONNECT_ATTRS) are ignored.
    Ok(HandshakeResponse {
        caps,
        max_packet,
        charset,
        user,
        auth,
        database,
        plugin,
    })
}

/// Ask the client to redo authentication with `mysql_native_password`.
pub fn auth_switch_request(scramble: &[u8; 20]) -> Vec<u8> {
    let mut p = vec![0xFE];
    p.extend_from_slice(AUTH_PLUGIN.as_bytes());
    p.push(0);
    p.extend_from_slice(scramble);
    p.push(0);
    p
}

/// An OK packet; with `eof_header` it starts with 0xFE (end of a result set under DEPRECATE_EOF).
pub fn ok_packet(affected: u64, last_insert_id: u64, status: u16, eof_header: bool) -> Vec<u8> {
    let mut p = vec![if eof_header { 0xFE } else { 0x00 }];
    write_lenenc_int(&mut p, affected);
    write_lenenc_int(&mut p, last_insert_id);
    p.extend_from_slice(&status.to_le_bytes());
    p.extend_from_slice(&0u16.to_le_bytes());
    p
}

/// An ERR packet.
pub fn err_packet(code: u16, sqlstate: &str, msg: &str) -> Vec<u8> {
    let mut p = vec![0xFF];
    p.extend_from_slice(&code.to_le_bytes());
    p.push(b'#');
    p.extend_from_slice(sqlstate.as_bytes());
    p.extend_from_slice(msg.as_bytes());
    p
}

/// A classic EOF packet.
pub fn eof_packet(status: u16) -> Vec<u8> {
    let mut p = vec![0xFE];
    p.extend_from_slice(&0u16.to_le_bytes());
    p.extend_from_slice(&status.to_le_bytes());
    p
}

/// A ColumnDefinition41 packet for a result column.
pub fn column_def(name: &str, ty: &ColumnType) -> Vec<u8> {
    // (type byte, length, charset, flags, decimals)
    let (type_byte, len, charset, mut flags, decimals): (u8, u32, u16, u16, u8) = match &ty.ty {
        Some(DataType::TinyInt | DataType::Boolean) => {
            (0x01, 4, CHARSET_BINARY, FLAG_BINARY | FLAG_NUM, 0)
        }
        Some(DataType::Int) => (0x03, 11, CHARSET_BINARY, FLAG_BINARY | FLAG_NUM, 0),
        Some(DataType::BigInt) => (0x08, 20, CHARSET_BINARY, FLAG_BINARY | FLAG_NUM, 0),
        Some(DataType::Double) => (0x05, 22, CHARSET_BINARY, FLAG_BINARY | FLAG_NUM, 31),
        Some(DataType::Varchar(n)) => (0xFD, n.saturating_mul(4), CHARSET_UTF8MB4 as u16, 0, 0),
        Some(DataType::Text) => (0xFC, 262_140, CHARSET_UTF8MB4 as u16, FLAG_BLOB, 0),
        Some(DataType::Date) => (0x0A, 10, CHARSET_BINARY, FLAG_BINARY, 0),
        Some(DataType::DateTime) => (0x0C, 19, CHARSET_BINARY, FLAG_BINARY, 0),
        None => (0x06, 0, CHARSET_BINARY, FLAG_BINARY, 0),
    };
    if ty.not_null {
        flags |= FLAG_NOT_NULL;
    }
    if ty.primary_key {
        flags |= FLAG_PRI_KEY;
    }
    if ty.auto_increment {
        flags |= FLAG_AUTO_INCREMENT;
    }
    let mut p = Vec::new();
    write_lenenc_str(&mut p, b"def");
    write_lenenc_str(&mut p, b""); // schema
    write_lenenc_str(&mut p, b""); // table
    write_lenenc_str(&mut p, b""); // org_table
    write_lenenc_str(&mut p, name.as_bytes());
    write_lenenc_str(&mut p, b""); // org_name
    p.push(0x0C);
    p.extend_from_slice(&charset.to_le_bytes());
    p.extend_from_slice(&len.to_le_bytes());
    p.push(type_byte);
    p.extend_from_slice(&flags.to_le_bytes());
    p.push(decimals);
    p.extend_from_slice(&[0, 0]);
    p
}

/// A text-protocol result row: NULL is 0xFB, everything else a lenenc string.
pub fn text_row(values: &[Value]) -> Vec<u8> {
    let mut p = Vec::new();
    for v in values {
        match v {
            Value::Null => p.push(0xFB),
            other => write_lenenc_str(&mut p, other.to_string().as_bytes()),
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_v10_layout() {
        let s = *b"0123456789abcdefghij";
        let caps = CLIENT_PROTOCOL_41 | CLIENT_PLUGIN_AUTH | CLIENT_DEPRECATE_EOF;
        let p = handshake_v10(9, &s, caps);
        assert_eq!(p[0], 10);
        let v = b"8.0.30-RustQL\0";
        assert_eq!(&p[1..1 + v.len()], v);
        let mut i = 1 + v.len();
        assert_eq!(&p[i..i + 4], &9u32.to_le_bytes());
        assert_eq!(&p[i + 4..i + 12], &s[..8]);
        assert_eq!(p[i + 12], 0);
        i += 13;
        assert_eq!(&p[i..i + 2], &(caps as u16).to_le_bytes());
        assert_eq!(p[i + 2], 45);
        assert_eq!(&p[i + 3..i + 5], &[2, 0]);
        assert_eq!(&p[i + 5..i + 7], &((caps >> 16) as u16).to_le_bytes());
        assert_eq!(p[i + 7], 21);
        assert_eq!(&p[i + 8..i + 18], &[0; 10]);
        assert_eq!(&p[i + 18..i + 30], &s[8..]);
        assert_eq!(p[i + 30], 0);
        assert_eq!(&p[i + 31..], b"mysql_native_password\0");
    }

    fn response(caps: u32, auth_lenenc: bool) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&caps.to_le_bytes());
        p.extend_from_slice(&0x0100_0000u32.to_le_bytes());
        p.push(255);
        p.extend_from_slice(&[0; 23]);
        p.extend_from_slice(b"root\0");
        let auth = [0xAB; 20];
        if auth_lenenc {
            write_lenenc_str(&mut p, &auth);
        } else {
            p.push(20);
            p.extend_from_slice(&auth);
        }
        if caps & CLIENT_CONNECT_WITH_DB != 0 {
            p.extend_from_slice(b"shop\0");
        }
        if caps & CLIENT_PLUGIN_AUTH != 0 {
            p.extend_from_slice(b"caching_sha2_password\0");
        }
        if caps & CLIENT_CONNECT_ATTRS != 0 {
            let mut attrs = Vec::new();
            write_lenenc_str(&mut attrs, b"_client_name");
            write_lenenc_str(&mut attrs, b"libmysql");
            write_lenenc_int(&mut p, attrs.len() as u64);
            p.extend_from_slice(&attrs);
        }
        p
    }

    #[test]
    fn parses_mysql_8_handshake_response() {
        let caps = CLIENT_PROTOCOL_41
            | CLIENT_CONNECT_WITH_DB
            | CLIENT_SECURE_CONNECTION
            | CLIENT_PLUGIN_AUTH
            | CLIENT_CONNECT_ATTRS
            | CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA;
        let r = parse_handshake_response(&response(caps, true)).unwrap();
        assert_eq!(r.caps, caps);
        assert_eq!(r.max_packet, 0x0100_0000);
        assert_eq!(r.charset, 255);
        assert_eq!(r.user, "root");
        assert_eq!(r.auth, vec![0xAB; 20]);
        assert_eq!(r.database.as_deref(), Some("shop"));
        assert_eq!(r.plugin.as_deref(), Some("caching_sha2_password"));
    }

    #[test]
    fn parses_one_byte_auth_length_without_db_or_plugin() {
        let caps = CLIENT_PROTOCOL_41 | CLIENT_SECURE_CONNECTION;
        let r = parse_handshake_response(&response(caps, false)).unwrap();
        assert_eq!(r.auth, vec![0xAB; 20]);
        assert_eq!(r.database, None);
        assert_eq!(r.plugin, None);
    }

    #[test]
    fn rejects_response_without_protocol_41() {
        let p = response(CLIENT_SECURE_CONNECTION, false);
        assert!(parse_handshake_response(&p).is_err());
        let ssl = response(
            CLIENT_PROTOCOL_41 | CLIENT_SSL | CLIENT_SECURE_CONNECTION,
            false,
        );
        assert!(parse_handshake_response(&ssl).is_err());
        assert!(parse_handshake_response(&[1, 2, 3]).is_err());
    }

    #[test]
    fn lenenc_round_trip() {
        for v in [
            0u64,
            250,
            251,
            0xFFFF,
            0x1_0000,
            0xFF_FFFF,
            0x100_0000,
            u64::MAX,
        ] {
            let mut b = Vec::new();
            write_lenenc_int(&mut b, v);
            let mut pos = 0;
            assert_eq!(read_lenenc_int(&b, &mut pos).unwrap(), v);
            assert_eq!(pos, b.len());
        }
    }

    #[test]
    fn ok_err_eof_encoding() {
        assert_eq!(ok_packet(3, 7, 2, false), [0x00, 3, 7, 2, 0, 0, 0]);
        assert_eq!(ok_packet(3, 7, 2, true)[0], 0xFE);
        assert_eq!(
            err_packet(1146, "42S02", "x"),
            [0xFF, 0x7A, 0x04, b'#', b'4', b'2', b'S', b'0', b'2', b'x']
        );
        assert_eq!(eof_packet(2), [0xFE, 0, 0, 2, 0]);
        let sw = auth_switch_request(b"0123456789abcdefghij");
        assert_eq!(sw[0], 0xFE);
        assert_eq!(*sw.last().unwrap(), 0);
    }

    #[test]
    fn text_row_encodes_null_and_values() {
        let row = text_row(&[Value::Null, Value::Int(-5), Value::Text("hé".into())]);
        assert_eq!(row, [0xFB, 2, b'-', b'5', 3, 0x68, 0xC3, 0xA9]);
    }

    #[test]
    fn column_def_for_int_pk() {
        let ty = ColumnType {
            ty: Some(DataType::Int),
            not_null: true,
            primary_key: true,
            auto_increment: true,
        };
        let p = column_def("id", &ty);
        // def, "", "", "", "id", "" then 0x0c.
        let mut expect = vec![3, b'd', b'e', b'f', 0, 0, 0, 2, b'i', b'd', 0, 0x0C];
        expect.extend_from_slice(&63u16.to_le_bytes());
        expect.extend_from_slice(&11u32.to_le_bytes());
        expect.push(0x03);
        let flags: u16 = 1 | 2 | 512 | 32768 | 128;
        expect.extend_from_slice(&flags.to_le_bytes());
        expect.extend_from_slice(&[0, 0, 0]);
        assert_eq!(p, expect);
    }

    #[test]
    fn column_def_string_and_null_types() {
        let v = column_def(
            "n",
            &ColumnType {
                ty: Some(DataType::Varchar(10)),
                not_null: false,
                primary_key: false,
                auto_increment: false,
            },
        );
        let tail = &v[v.len() - 12..];
        assert_eq!(&tail[..2], &45u16.to_le_bytes());
        assert_eq!(&tail[2..6], &40u32.to_le_bytes());
        assert_eq!(tail[6], 0xFD);
        let n = column_def(
            "x",
            &ColumnType {
                ty: None,
                not_null: false,
                primary_key: false,
                auto_increment: false,
            },
        );
        let tail = &n[n.len() - 12..];
        assert_eq!(tail[6], 0x06);
        assert_eq!(&tail[..2], &63u16.to_le_bytes());
    }
}
