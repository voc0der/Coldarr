//! Runs Coldarr itself, for what only shows from outside: its exit status, and signals.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};

fn coldarr(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coldarr"));
    command.args(args).env_clear();
    // Where to write what ran, when coverage is being measured.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

#[test]
fn a_command_that_fails_exits_with_1() {
    let dir = tempfile::tempdir().unwrap();
    for (args, status, out, err) in [
        (vec!["version"], 0, "dev", ""),
        (vec!["--help"], 0, "Storage-tiering balancer", ""),
        (vec!["report"], 1, "", "error: "),
        (vec!["no-such-command"], 1, "", "unrecognized subcommand"),
    ] {
        let ran = coldarr(&args).current_dir(dir.path()).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(ran.status.code(), Some(status), "{args:?}");
        assert!(
            text(&ran.stdout).contains(out),
            "{args:?}: {}",
            text(&ran.stdout)
        );
        assert!(
            text(&ran.stderr).contains(err),
            "{args:?}: {}",
            text(&ran.stderr)
        );
    }
}

/// Stops Coldarr if a test fails before it has.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts serving on a port that's likely free: which one is only known once it's taken.
/// Returns its log from there on.
fn serve(mut command: Command, addr: SocketAddr) -> (Running, impl Iterator<Item = String>) {
    command.env("COLDARR_PASSWORD", "pw").stderr(Stdio::piped());
    let mut running = Running(command.spawn().unwrap());
    let log = BufReader::new(running.0.stderr.take().unwrap());
    let mut lines = log.lines().map(Result::unwrap);
    let want = format!("coldarr web GUI listening on {addr}");
    assert!(
        lines.any(|line| line.ends_with(&want)),
        "it stopped without serving"
    );
    (running, lines)
}

fn free_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn is_healthy(addr: SocketAddr) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(b"GET /healthz HTTP/1.0\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("\r\n\r\nok"), "{response}");
}

fn stop(mut running: Running, signal: &str) -> Option<i32> {
    let pid = running.0.id().to_string();
    let sent = Command::new("kill").args(["-s", signal, &pid]).status();
    assert!(sent.unwrap().success());
    running.0.wait().unwrap().code()
}

/// A container's first process only gets the signals it handles, so without handling them
/// `docker stop` would wait ten seconds and then kill Coldarr.
#[test]
fn serving_stops_on_a_signal() {
    for (signal, status) in [("TERM", 143), ("INT", 130)] {
        let (dir, addr) = (tempfile::tempdir().unwrap(), free_address());
        let mut command = coldarr(&["serve", "--listen", &addr.to_string()]);
        command.current_dir(dir.path());
        let (running, _log) = serve(command, addr);
        is_healthy(addr);
        assert_eq!(stop(running, signal), Some(status));
    }
}

/// Too many connections at once are more than Coldarr can take, but not the end of it.
#[test]
fn serving_survives_running_out_of_files() {
    let (dir, addr) = (tempfile::tempdir().unwrap(), free_address());
    let limited = coldarr(&["serve", "--listen", &addr.to_string()]);
    let mut command = Command::new("sh");
    command
        .args(["-c", r#"ulimit -n 40; exec "$0" "$@""#])
        .arg(limited.get_program())
        .args(limited.get_args())
        .env_clear()
        .envs(limited.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .current_dir(dir.path());
    let (running, mut log) = serve(command, addr);
    let connections: Vec<_> = (0..60).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let failed = "webui: accepting a connection failed: Too many open files";
    assert!(log.any(|line| line.contains(failed)));
    drop(connections);
    is_healthy(addr);
    assert_eq!(stop(running, "TERM"), Some(143));
}
