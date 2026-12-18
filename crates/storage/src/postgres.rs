use crate::{Cell, Error, PostgresConfig, Result, Row, Sql, TlsMode};
use bytes::BytesMut;
use native_tls::{Certificate, TlsConnector};
use postgres_native_tls::MakeTlsConnector;
use std::{
    error::Error as _,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_postgres::{
    config::SslMode,
    types::{IsNull, ToSql, Type},
    Client, Config, NoTls,
};

enum Response {
    Rows(Vec<Row>),
    Count(usize),
    Unit,
}
enum Operation {
    Query(Vec<Cell>),
    Execute(Vec<Cell>),
    Batch,
    Stop,
}
struct Command {
    name: &'static str,
    sql: String,
    operation: Operation,
    reply: mpsc::SyncSender<Result<Response>>,
}
pub(crate) struct Worker {
    sender: UnboundedSender<Command>,
    completed: Option<mpsc::Receiver<Result<()>>>,
    alive: Arc<AtomicBool>,
}

struct ConnectionLiveness(Arc<AtomicBool>);

impl Drop for ConnectionLiveness {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn io_runtime() -> Result<tokio::runtime::Handle> {
    static RUNTIME: Mutex<Option<tokio::runtime::Runtime>> = Mutex::new(None);
    let mut shared = RUNTIME
        .lock()
        .map_err(|_| Error::Unavailable("PostgreSQL I/O runtime"))?;
    match shared.as_ref() {
        Some(runtime) => Ok(runtime.handle().clone()),
        None => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("aros-postgres")
                .enable_all()
                .build()?;
            let handle = runtime.handle().clone();
            *shared = Some(runtime);
            Ok(handle)
        }
    }
}

fn failure(operation: &'static str, error: tokio_postgres::Error) -> Error {
    match error.code() {
        Some(code) => Error::Postgres {
            operation,
            code: code.code().into(),
        },
        None if error.is_closed()
            || error.source().is_some_and(|source| source.is::<std::io::Error>()) =>
        {
            Error::Unavailable(operation)
        }
        None => Error::PostgresClient { operation, source: error },
    }
}
fn wait<T>(receiver: mpsc::Receiver<Result<T>>) -> Result<T> {
    let receive = || {
        receiver
            .recv()
            .map_err(|_| Error::Unavailable("worker response"))?
    };
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(receive)
    } else {
        receive()
    }
}

impl Worker {
    pub(crate) fn open(config: &PostgresConfig, namespace: &str) -> Result<Self> {
        if namespace.is_empty()
            || namespace.len() > 63
            || !namespace
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_lowercase() || (i > 0 && c.is_ascii_digit()))
        {
            return Err(Error::Configuration(
                "namespace must be a lowercase SQL identifier of 1..63 bytes",
            ));
        }
        if config.connection_ref.is_empty()
            || !config
                .connection_ref
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
        {
            return Err(Error::Configuration(
                "connection_ref must name an environment variable",
            ));
        }
        if config.connect_timeout_ms == 0
            || config.operation_timeout_ms == 0
            || config.operation_timeout_ms > i32::MAX as u64
        {
            return Err(Error::Configuration("database timeouts must be positive; operation_timeout_ms must fit PostgreSQL milliseconds"));
        }
        let config = config.clone();
        let namespace = namespace.to_owned();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = alive.clone();
        let (sender, receiver) = unbounded_channel::<Command>();
        let (ready, initialized) = mpsc::sync_channel(1);
        let (finished, completed) = mpsc::sync_channel(1);
        io_runtime()?.spawn(async move {
            let (client, mut driver) = match connect(&config, &namespace, worker_alive.clone()).await {
                Ok(connection) => connection,
                Err(error) => {
                    worker_alive.store(false, Ordering::Release);
                    let _ = ready.send(Err(error));
                    let _ = finished.send(Ok(()));
                    return;
                }
            };
            let commands = tokio::spawn(execute_commands(
                client,
                receiver,
                Duration::from_millis(config.operation_timeout_ms),
                worker_alive.clone(),
            ));
            let _ = ready.send(Ok(()));
            let completed_normally = matches!(commands.await, Ok(true));
            worker_alive.store(false, Ordering::Release);
            if !completed_normally
                || tokio::time::timeout(Duration::from_millis(config.operation_timeout_ms), &mut driver)
                    .await
                    .is_err()
            {
                driver.abort();
                let _ = driver.await;
            }
            let _ = finished.send(Ok(()));
        });
        if let Err(error) = wait(initialized) {
            let _ = wait(completed);
            return Err(error);
        }
        Ok(Self {
            sender,
            completed: Some(completed),
            alive,
        })
    }
    pub(crate) fn is_usable(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
    pub(crate) fn liveness(&self) -> Arc<AtomicBool> {
        self.alive.clone()
    }
    fn request(&self, sql: Sql<'_>, operation: Operation) -> Result<Response> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.sender
            .send(Command {
                name: sql.name,
                sql: sql.postgres.into(),
                operation,
                reply,
            })
            .map_err(|_| Error::Unavailable(sql.name))?;
        wait(receiver)
    }
    pub(crate) fn batch(&self, sql: Sql<'_>) -> Result<()> {
        match self.request(sql, Operation::Batch)? {
            Response::Unit => Ok(()),
            _ => Err(Error::Configuration("unexpected database response")),
        }
    }
    pub(crate) fn execute(&self, sql: Sql<'_>, parameters: Vec<Cell>) -> Result<usize> {
        match self.request(sql, Operation::Execute(parameters))? {
            Response::Count(n) => Ok(n),
            _ => Err(Error::Configuration("unexpected database response")),
        }
    }
    pub(crate) fn query(&self, sql: Sql<'_>, parameters: Vec<Cell>) -> Result<Vec<Row>> {
        match self.request(sql, Operation::Query(parameters))? {
            Response::Rows(rows) => Ok(rows),
            _ => Err(Error::Configuration("unexpected database response")),
        }
    }
    pub(crate) fn acquire_owner(&self, key: i64) -> Result<()> {
        let sql = Sql::new(
            "acquire namespace owner",
            "",
            "SELECT pg_try_advisory_lock(hashtextextended(current_schema(),$1))",
        );
        let rows = self.query(sql, vec![Cell::Integer(key)])?;
        if rows.first().ok_or(Error::NoRows)?.get::<_, bool>(0)? {
            Ok(())
        } else {
            Err(Error::AlreadyOwned)
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.request(Sql::new("close database session", "", ""), Operation::Stop);
        if let Some(completed) = self.completed.take() {
            let _ = wait(completed);
        }
    }
}

async fn execute_commands(
    client: Client,
    mut receiver: UnboundedReceiver<Command>,
    duration: Duration,
    alive: Arc<AtomicBool>,
) -> bool {
    while let Some(command) = receiver.recv().await {
        if matches!(command.operation, Operation::Stop) {
            alive.store(false, Ordering::Release);
            let _ = command.reply.send(Ok(Response::Unit));
            return true;
        }
        if client.is_closed() {
            alive.store(false, Ordering::Release);
            let _ = command.reply.send(Err(Error::Unavailable(command.name)));
            return false;
        }
        let (result, fence) = match tokio::time::timeout(duration, perform(&client, &command)).await {
            Ok(result) => {
                let fence = matches!(result, Err(Error::Unavailable(_) | Error::Timeout(_)));
                (result, fence)
            }
            Err(_) => (Err(Error::Timeout(command.name)), true),
        };
        if fence {
            alive.store(false, Ordering::Release);
        }
        let _ = command.reply.send(result);
        if fence {
            return false;
        }
    }
    true
}

async fn connect(
    settings: &PostgresConfig,
    namespace: &str,
    alive: Arc<AtomicBool>,
) -> Result<(Client, tokio::task::JoinHandle<()>)> {
    let value = std::env::var(&settings.connection_ref)
        .map_err(|_| Error::Configuration("PostgreSQL connection_ref is not set"))?;
    let mut config = Config::from_str(&value)
        .map_err(|_| Error::Configuration("PostgreSQL connection settings are invalid"))?;
    let timeout = Duration::from_millis(settings.connect_timeout_ms);
    config
        .connect_timeout(timeout)
        .application_name("aros-domain-storage");
    let (client, driver) = match settings.tls_mode {
        TlsMode::Disable => {
            config.ssl_mode(SslMode::Disable);
            let (client, connection) = tokio::time::timeout(timeout, config.connect(NoTls))
                .await
                .map_err(|_| Error::Timeout("connect"))?
                .map_err(|e| failure("connect", e))?;
            (
                client,
                tokio::spawn(async move {
                    let _liveness = ConnectionLiveness(alive);
                    let _ = connection.await;
                }),
            )
        }
        TlsMode::VerifyFull => {
            config.ssl_mode(SslMode::Require);
            let tls = prepare_tls(settings).await?;
            let (client, connection) = tokio::time::timeout(timeout, config.connect(tls))
                .await
                .map_err(|_| Error::Timeout("connect"))?
                .map_err(|e| failure("connect", e))?;
            (
                client,
                tokio::spawn(async move {
                    let _liveness = ConnectionLiveness(alive);
                    let _ = connection.await;
                }),
            )
        }
    };
    // Identifiers are validated above. A transaction lock serializes only the
    // schema's creation, independent from any domain execution-owner policy.
    let bootstrap=format!("BEGIN; SELECT pg_advisory_xact_lock(hashtextextended('aros-storage:{namespace}',0)); CREATE SCHEMA IF NOT EXISTS \"{namespace}\"; SET search_path TO \"{namespace}\"; SET statement_timeout={}; COMMIT;",settings.operation_timeout_ms);
    match tokio::time::timeout(
        Duration::from_millis(settings.operation_timeout_ms),
        client.batch_execute(&bootstrap),
    )
    .await
    {
        Ok(Ok(())) => Ok((client, driver)),
        result => {
            driver.abort();
            let _ = driver.await;
            match result {
                Ok(Err(error)) => Err(failure("namespace initialization", error)),
                _ => Err(Error::Timeout("namespace initialization")),
            }
        }
    }
}

async fn prepare_tls(settings: &PostgresConfig) -> Result<MakeTlsConnector> {
    let certificate = settings.tls_ca_file.clone();
    tokio::task::spawn_blocking(move || {
        let mut builder = TlsConnector::builder();
        if let Some(path) = certificate {
            let pem = std::fs::read(path)
                .map_err(|_| Error::Configuration("PostgreSQL TLS CA file cannot be read"))?;
            builder.add_root_certificate(Certificate::from_pem(&pem)
                .map_err(|_| Error::Configuration("PostgreSQL TLS CA certificate is invalid"))?);
        }
        builder.build().map(MakeTlsConnector::new)
            .map_err(|_| Error::Configuration("PostgreSQL TLS setup failed"))
    }).await.map_err(|_| Error::Unavailable("PostgreSQL TLS preparation"))?
}

async fn perform(client: &Client, command: &Command) -> Result<Response> {
    let parameters = match &command.operation {
        Operation::Batch => {
            client
                .batch_execute(&command.sql)
                .await
                .map_err(|e| failure(command.name, e))?;
            return Ok(Response::Unit);
        }
        Operation::Query(parameters) | Operation::Execute(parameters) => parameters,
        Operation::Stop => return Ok(Response::Unit),
    };
    let parameters = parameters.iter().map(Parameter).collect::<Vec<_>>();
    let arguments = parameters
        .iter()
        .map(|p| p as &(dyn ToSql + Sync))
        .collect::<Vec<_>>();
    match command.operation {
        Operation::Query(_) => {
            let rows = client
                .query(&command.sql, &arguments)
                .await
                .map_err(|e| failure(command.name, e))?;
            let rows = rows
                .into_iter()
                .map(|row| {
                    let mut values = Vec::with_capacity(row.len());
                    let mut columns = Vec::with_capacity(row.len());
                    for (index, column) in row.columns().iter().enumerate() {
                        columns.push(column.name().into());
                        values.push(cell(&row, index, column.type_())?);
                    }
                    Ok(Row { columns, values })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Response::Rows(rows))
        }
        Operation::Execute(_) => Ok(Response::Count(
            client
                .execute(&command.sql, &arguments)
                .await
                .map_err(|e| failure(command.name, e))? as usize,
        )),
        _ => unreachable!(),
    }
}

fn cell(row: &tokio_postgres::Row, index: usize, kind: &Type) -> Result<Cell> {
    macro_rules! get {
        ($t:ty,$map:expr) => {
            row.try_get::<_, Option<$t>>(index)
                .map_err(|source| Error::PostgresClient { operation: "decode result", source })?
                .map($map)
                .unwrap_or(Cell::Null)
        };
    }
    Ok(match *kind {
        Type::BOOL => get!(bool, |v| Cell::Integer(i64::from(v))),
        Type::INT2 => get!(i16, |v| Cell::Integer(v as i64)),
        Type::INT4 => get!(i32, |v| Cell::Integer(v as i64)),
        Type::INT8 => get!(i64, Cell::Integer),
        Type::FLOAT4 => get!(f32, |v| Cell::Real(v as f64)),
        Type::FLOAT8 => get!(f64, Cell::Real),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => get!(String, Cell::Text),
        Type::JSON | Type::JSONB => get!(serde_json::Value, |v| Cell::Text(v.to_string())),
        Type::BYTEA => get!(Vec<u8>, Cell::Blob),
        _ => return Err(Error::Configuration(
            "unsupported PostgreSQL result type; cast explicitly in the owning repository query",
        )),
    })
}

#[derive(Debug)]
struct Parameter<'a>(&'a Cell);
impl ToSql for Parameter<'_> {
    fn to_sql(
        &self,
        kind: &Type,
        buffer: &mut BytesMut,
    ) -> std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self.0 {
            Cell::Null => Ok(IsNull::Yes),
            Cell::Integer(value) => match *kind {
                Type::BOOL => (*value != 0).to_sql(kind, buffer),
                Type::INT2 => i16::try_from(*value)?.to_sql(kind, buffer),
                Type::INT4 => i32::try_from(*value)?.to_sql(kind, buffer),
                Type::INT8 => value.to_sql(kind, buffer),
                Type::FLOAT4 => (*value as f32).to_sql(kind, buffer),
                Type::FLOAT8 => (*value as f64).to_sql(kind, buffer),
                _ => Err("repository supplied an integer for an incompatible SQL parameter".into()),
            },
            Cell::Real(value) => match *kind {
                Type::FLOAT4 => (*value as f32).to_sql(kind, buffer),
                Type::FLOAT8 => value.to_sql(kind, buffer),
                _ => Err(
                    "repository supplied a real number for an incompatible SQL parameter".into(),
                ),
            },
            Cell::Text(value) if matches!(*kind, Type::JSON | Type::JSONB) => {
                serde_json::from_str::<serde_json::Value>(value)?.to_sql(kind, buffer)
            }
            Cell::Text(value)
                if matches!(
                    *kind,
                    Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME
                ) =>
            {
                value.to_sql(kind, buffer)
            }
            Cell::Blob(value) if *kind == Type::BYTEA => value.to_sql(kind, buffer),
            _ => Err("repository supplied an incompatible SQL parameter".into()),
        }
    }
    fn accepts(kind: &Type) -> bool {
        matches!(
            *kind,
            Type::BOOL
                | Type::INT2
                | Type::INT4
                | Type::INT8
                | Type::FLOAT4
                | Type::FLOAT8
                | Type::TEXT
                | Type::VARCHAR
                | Type::BPCHAR
                | Type::NAME
                | Type::JSON
                | Type::JSONB
                | Type::BYTEA
        )
    }
    tokio_postgres::types::to_sql_checked!();
}
