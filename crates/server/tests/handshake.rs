mod support;

use std::io;
use std::time::Duration;

use rustql_server::Config;
use rustql_server::proto::{SERVER_STATUS_AUTOCOMMIT, SERVER_STATUS_IN_TRANS};
use support::{Client, ClientOpts, Reply, ServerErr, start_server};

fn cfg(password: Option<&str>) -> Config {
    Config {
        password: password.map(str::to_string),
        ..Config::default()
    }
}

fn native() -> ClientOpts {
    ClientOpts::default()
}

fn caching_sha2() -> ClientOpts {
    ClientOpts {
        plugin: "caching_sha2_password",
        ..ClientOpts::default()
    }
}

fn is_ok(r: &Reply) -> bool {
    matches!(r, Reply::Ok { .. })
}

#[test]
fn login_without_password() {
    let (addr, _db) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", None, native()).unwrap();
    match c.ping() {
        Reply::Ok { status, .. } => assert_eq!(status, SERVER_STATUS_AUTOCOMMIT),
        r => panic!("{r:?}"),
    }
    c.quit();
}

#[test]
fn login_with_password() {
    let (addr, _db) = start_server(cfg(Some("pw")));
    let mut c = Client::connect(addr, "root", "pw", None, native()).unwrap();
    assert!(is_ok(&c.ping()));
}

fn assert_denied(r: Result<Client, ServerErr>, user: &str, using: &str) {
    let e = r.err().expect("login must fail");
    assert_eq!(e.code, 1045);
    assert_eq!(e.state, "28000");
    assert_eq!(
        e.msg,
        format!("Access denied for user '{user}'@'127.0.0.1' (using password: {using})")
    );
}

#[test]
fn wrong_password_is_1045() {
    let (addr, _db) = start_server(cfg(Some("pw")));
    assert_denied(
        Client::connect(addr, "root", "nope", None, native()),
        "root",
        "YES",
    );
    // No password configured: any password is wrong.
    let (addr, _db2) = start_server(cfg(None));
    assert_denied(
        Client::connect(addr, "root", "x", None, native()),
        "root",
        "YES",
    );
}

#[test]
fn missing_password_is_1045_using_no() {
    let (addr, _db) = start_server(cfg(Some("pw")));
    assert_denied(
        Client::connect(addr, "root", "", None, native()),
        "root",
        "NO",
    );
}

#[test]
fn unknown_user_is_1045() {
    let (addr, _db) = start_server(cfg(None));
    assert_denied(
        Client::connect(addr, "bob", "", None, native()),
        "bob",
        "NO",
    );
}

#[test]
fn auth_switch_from_caching_sha2() {
    let (addr, _db) = start_server(cfg(Some("pw")));
    let mut c = Client::connect(addr, "root", "pw", None, caching_sha2()).unwrap();
    assert!(is_ok(&c.ping()));
    assert_denied(
        Client::connect(addr, "root", "bad", None, caching_sha2()),
        "root",
        "YES",
    );

    let (addr, _db2) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", None, caching_sha2()).unwrap();
    assert!(is_ok(&c.ping()));
}

#[test]
fn connect_with_db_good_and_bad() {
    let (addr, db) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", Some(db.name()), native()).unwrap();
    assert!(is_ok(&c.ping()));
    let e = Client::connect(addr, "root", "", Some("nosuch"), native())
        .err()
        .expect("unknown database");
    assert_eq!(e.code, 1049);
    assert_eq!(e.state, "42000");
    assert_eq!(e.msg, "Unknown database 'nosuch'");
}

#[test]
fn ping_and_init_db() {
    let (addr, db) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", None, native()).unwrap();
    assert!(is_ok(&c.ping()));
    assert!(is_ok(&c.init_db(db.name())));
    match c.init_db("nosuch") {
        Reply::Err { code, state, msg } => {
            assert_eq!((code, state.as_str()), (1049, "42000"));
            assert_eq!(msg, "Unknown database 'nosuch'");
        }
        r => panic!("{r:?}"),
    }
    assert!(is_ok(&c.ping()));
}

#[test]
fn unknown_command_is_1047() {
    let (addr, _db) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", None, native()).unwrap();
    for cmd in [&[0x7Fu8][..], &[0x04, b't', 0], &[]] {
        match c.raw_command(cmd) {
            Reply::Err { code, state, msg } => {
                assert_eq!((code, state.as_str()), (1047, "08S01"));
                assert_eq!(msg, "Unknown command");
            }
            r => panic!("{r:?}"),
        }
    }
    assert!(is_ok(&c.ping()));
}

#[test]
fn reset_connection_rolls_back() {
    let (addr, db) = start_server(cfg(None));
    let mut c = Client::connect(addr, "root", "", Some(db.name()), native()).unwrap();
    let ok = |r: Vec<Reply>| assert!(r.iter().all(is_ok), "{r:?}");
    ok(c.query(b"CREATE TABLE t (id INT PRIMARY KEY)"));
    ok(c.query(b"BEGIN"));
    match &c.query(b"INSERT INTO t VALUES (1)")[..] {
        [Reply::Ok { status, .. }] => assert_ne!(status & SERVER_STATUS_IN_TRANS, 0),
        r => panic!("{r:?}"),
    }
    match c.reset() {
        Reply::Ok { status, .. } => assert_eq!(status, SERVER_STATUS_AUTOCOMMIT),
        r => panic!("{r:?}"),
    }
    match &c.query(b"SELECT COUNT(*) FROM t")[..] {
        [Reply::Rows { rows, .. }] => assert_eq!(rows, &[vec![Some("0".to_string())]]),
        r => panic!("{r:?}"),
    }
    // The selected database survives the reset, as in MySQL.
    match &c.query(b"SELECT DATABASE()")[..] {
        [Reply::Rows { rows, .. }] => assert_eq!(rows, &[vec![Some(db.name().to_string())]]),
        r => panic!("{r:?}"),
    }
}

#[test]
fn wait_timeout_closes_idle_connection() {
    let (addr, _db) = start_server(Config {
        wait_timeout: Duration::from_secs(1),
        ..Config::default()
    });
    let mut c = Client::connect(addr, "root", "", None, native()).unwrap();
    assert!(is_ok(&c.ping()));
    std::thread::sleep(Duration::from_millis(2500));
    let e = c
        .try_command(&[0x0E])
        .expect_err("connection must be closed");
    assert!(
        matches!(
            e.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
        ),
        "{e:?}"
    );
}
