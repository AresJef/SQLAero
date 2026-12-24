//! Isolated native fixture helpers shared by the integration binaries.
pub mod cleanup;
use mysql_common::serde_json::Value;
use sqlaero_core::charset;
use sqlaero_core::session::connect::{
    Authenticated, ConnectParams, ConnectTls, Endpoint, Establish,
};
use sqlaero_core::session::initialize::{Initialize, Options};
use sqlaero_core::transport::channel::ControlStep;
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
use sqlaero_core::transport::{
    compression,
    tls::{self, Mode, Version},
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

/// Locate the explicitly selected isolated server directory.
pub fn root() -> PathBuf {
    std::env::var_os("SQLAERO_TEST_MYSQL_ROOT")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .expect("set SQLAERO_TEST_MYSQL_ROOT to a nonempty isolated fixture path")
}

/// Resolve an explicit certificate directory or the fixture default.
pub fn tls_dir() -> PathBuf {
    std::env::var_os("SQLAERO_TEST_TLS")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join("tls"))
}

/// Read one server’s fixture metadata.
pub fn state(root: &Path, label: &str) -> Value {
    mysql_common::serde_json::from_slice(
        &std::fs::read(root.join(label).join("state.json")).unwrap(),
    )
    .unwrap()
}

/// Reject overrides that disagree with the port selected at startup.
pub fn port(label: &str, state: &Value) -> u16 {
    let port = state["port"].as_str().unwrap().parse().unwrap();
    assert_ne!(port, 0);
    if let Some(value) = std::env::var_os(format!("SQLAERO_TEST_MYSQL_PORT_{label}")) {
        assert_eq!(
            value.to_str().unwrap().parse::<u16>().unwrap(),
            port,
            "fixture port conflicts with state.json"
        );
    }
    port
}

/// Build authentication parameters for a local socket or TCP.
pub fn configuration(
    root: &Path,
    label: &str,
    local: bool,
    mode: Option<Mode>,
    name: &str,
) -> ConnectParams {
    let local = local && !cfg!(windows);
    let values = state(root, label);
    let password = values["test_password"]
        .as_str()
        .unwrap()
        .as_bytes()
        .to_vec();
    let prepared = mode.map(|mode| {
        let roots = if mode == Mode::Required {
            None
        } else {
            Some(tls::certificates(&std::fs::read(tls_dir().join("ca.pem")).unwrap()).unwrap())
        };
        ConnectTls {
            minimum: tls::Version::Tls12,
            maximum: None,
            config: tls::client_config(
                mode,
                Version::Tls12,
                None,
                tls::CaMode::Replace,
                roots,
                None,
            )
            .unwrap()
            .unwrap(),
            name: name.to_owned().try_into().unwrap(),
        }
    });
    ConnectParams {
        endpoint: if local {
            Endpoint::Unix(root.join(format!("{label}.sock")))
        } else {
            Endpoint::Tcp {
                keepalive: Some(60),
                host: "127.0.0.1".to_owned(),
                port: port(label, &values),
            }
        },
        user: "sqlaero".to_owned(),
        password: Zeroizing::new(password),
        database: Some("sqlaero_test".to_owned()),
        tls: prepared,
        server_public_key: if !local && mode.is_none() {
            Some(sqlaero_core::session::connect::PublicKeySource::Path(
                root.join(label).join("data/public_key.pem"),
            ))
        } else {
            None
        },
        compression: Default::default(),
        multi_statements: false,
        local_infile: false,
        connect_timeout: Some(Duration::from_secs(5)),
        read_timeout: Some(Duration::from_secs(2)),
        write_timeout: Some(Duration::from_secs(2)),
        max_send: 64 * 1024 * 1024,
        max_receive: 64 * 1024 * 1024,
    }
}

/// Packet and result limit for initialized sessions.
pub const LIMIT: usize = 16 * 1024 * 1024;

/// Initialize a command session using the selected transport.
pub fn connect(
    label: &str,
    compression: compression::Options,
    secure: bool,
    local_infile: bool,
) -> Authenticated {
    let mut parameters = configuration(
        &root(),
        label,
        !secure,
        secure.then_some(Mode::VerifyIdentity),
        "127.0.0.1",
    );
    let timeout = Some(Duration::from_secs(if local_infile { 15 } else { 3 }));
    parameters.read_timeout = timeout;
    parameters.write_timeout = timeout;
    parameters.max_send = LIMIT;
    parameters.max_receive = LIMIT;
    parameters.local_infile = local_infile;
    parameters.compression = compression;
    let options = Options {
        encoding: charset::resolve(None, None).unwrap(),
        autocommit: true,
        sql_mode: None,
        server_timeouts: [None, None, None, None],
        result_memory_limit: LIMIT,
    };
    let mut job = Initialize::new(Establish::new(parameters).unwrap(), options);
    loop {
        match job.advance().unwrap() {
            ControlStep::Ready(ready) => return ready.transport,
            ControlStep::Control => (),
        }
    }
}

/// Start a fresh operation budget for ordinary commands.
pub fn budget() -> IoBudget {
    operation_budget(10, 3)
}

/// Apply symmetric read and write limits to one operation.
pub fn operation_budget(total_seconds: u64, io_seconds: u64) -> IoBudget {
    let io = Some(Duration::from_secs(io_seconds));
    IoBudget::new(
        TimeoutKind::Operation,
        Some(Duration::from_secs(total_seconds)),
        io,
        io,
    )
}

/// Run administration SQL using only the selected fixture credentials.
pub fn fixture_sql(label: &str, sql: &str) -> Result<String, String> {
    let root = root();
    let state = state(&root, label);
    run_sql(&mut admin_command(&root, label, &state), sql)
}

fn admin_command(root: &Path, label: &str, state: &Value) -> Command {
    let mut command = Command::new(state["mysql"].as_str().unwrap());
    command
        .arg(format!(
            "--defaults-file={}",
            root.join(label).join("root.cnf").display()
        ))
        .args([
            "--no-login-paths",
            "--batch",
            "--skip-column-names",
            "--compression-algorithms=zlib,zstd,uncompressed",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run_sql(command: &mut Command, sql: &str) -> Result<String, String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    child
        .stdin
        .take()
        .ok_or("missing mysql stdin")?
        .write_all(sql.as_bytes())
        .map_err(|error| error.to_string())?;
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "isolated fixture administration failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

/// Generate an SQL identifier scoped to this process and invocation.
pub fn unique_name(prefix: &str) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}_{}_{nonce}", std::process::id())
}

/// Run compensating SQL on unwind or explicitly check it on success.
pub struct RestoreSql {
    command: Command,
    sql: Option<String>,
}

impl RestoreSql {
    /// Prepare the client command before changing server state.
    pub fn new(label: &str, sql: String) -> Self {
        let root = root();
        Self {
            command: admin_command(&root, label, &state(&root, label)),
            sql: Some(sql),
        }
    }
    /// Arrange cleanup for one procedure in the test database.
    pub fn procedure(label: &str, name: &str) -> Self {
        Self::new(
            label,
            format!("DROP PROCEDURE IF EXISTS sqlaero_test.{name}"),
        )
    }
    /// Check cleanup on the normal return path.
    pub fn restore(mut self) {
        run_sql(&mut self.command, self.sql.as_ref().unwrap()).unwrap();
        self.sql = None;
    }
}
impl Drop for RestoreSql {
    fn drop(&mut self) {
        if let Some(sql) = self.sql.take() {
            let _ = run_sql(&mut self.command, &sql);
        }
    }
}
