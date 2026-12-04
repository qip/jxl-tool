//! Single-instance channel: `jxl-tool enqueue` and a second GUI launch hand their paths to the
//! running GUI over a local socket (named pipe on Windows, abstract/UDS socket on Linux).

use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Stream, prelude::*};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Request {
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
    /// Start processing right away.
    #[serde(default)]
    pub start: bool,
}

fn socket_name() -> String {
    let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default();
    let user: String = user.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    format!("jxl-tool-{user}.sock")
}

/// Send a request to a running instance. Errors when none is listening.
pub fn send(req: &Request) -> io::Result<()> {
    let name = socket_name();
    let conn = Stream::connect(name.as_str().to_ns_name::<GenericNamespaced>()?)?;
    let mut conn = BufReader::new(conn);
    let mut line = serde_json::to_string(req).map_err(io::Error::other)?;
    line.push('\n');
    conn.get_mut().write_all(line.as_bytes())?;
    let mut reply = String::new();
    conn.read_line(&mut reply)?;
    if reply.trim() == "ok" { Ok(()) } else { Err(io::Error::other(format!("unexpected reply: {}", reply.trim()))) }
}

/// Listen for requests on a background thread. Fails with `AddrInUse` if another instance owns
/// the socket.
pub fn serve(handler: impl Fn(Request) + Send + 'static) -> io::Result<()> {
    let name = socket_name();
    let listener = ListenerOptions::new().name(name.as_str().to_ns_name::<GenericNamespaced>()?).create_sync()?;
    std::thread::Builder::new().name("jxl-ipc".into()).spawn(move || {
        for conn in listener.incoming().filter_map(Result::ok) {
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            if conn.read_line(&mut line).is_err() {
                continue;
            }
            match serde_json::from_str::<Request>(line.trim()) {
                Ok(req) => {
                    let _ = conn.get_mut().write_all(b"ok\n");
                    handler(req);
                }
                Err(e) => {
                    let _ = conn.get_mut().write_all(format!("error: {e}\n").as_bytes());
                }
            }
        }
    })?;
    Ok(())
}
