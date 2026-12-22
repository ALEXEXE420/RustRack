//! Login-Shell für Accounts ohne Konsole. sshd startet jeden Befehl und auch SFTP als `<shell> -c "…"`; hier kommt nur durch,
//! was der Client für die Verbindung zum Agent braucht, und SFTP, wenn der Account Dateien darf.

use crate::sys;
use rustrack_shared::protocol::encode;
use rustrack_shared::{BRIDGE_COMMAND, CHECK_COMMAND, Op, PROTOCOL_VERSION, Reply, Request, Response, SERVICE_NAME, SOCKET_PATH};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;

const SFTP: [&str; 4] =
    ["/usr/lib/openssh/sftp-server", "/usr/libexec/openssh/sftp-server", "/usr/lib/ssh/sftp-server", "/usr/libexec/sftp-server"];

fn may_files() -> Option<bool> {
    let mut s = UnixStream::connect(SOCKET_PATH).ok()?;
    s.write_all(encode(&Request { id: 1, op: Op::Hello { protocol: PROTOCOL_VERSION } }).as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    match serde_json::from_str(&line).ok()? {
        Response::Answer { result: Ok(Reply::Hello(i)), .. } => Some(i.rights.files),
        _ => None,
    }
}

pub fn run(command: &str) -> anyhow::Result<()> {
    if command == BRIDGE_COMMAND {
        return crate::serve::bridge();
    }
    if command == CHECK_COMMAND {
        crate::version();
        std::process::exit(if sys::run("systemctl", &["is-active", "--quiet", SERVICE_NAME]).is_ok() { 0 } else { 45 });
    }
    if SFTP.contains(&command) && may_files() == Some(true) {
        return Err(std::process::Command::new(command).exec().into());
    }
    eprintln!("Dieser Account hat dafür kein Recht.");
    std::process::exit(1);
}
