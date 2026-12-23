//! Applying logical changes to a real PostgreSQL server through
//! [`rusty_client`].
//!
//! [`ClientApplySink`] caches relation definitions from `pgoutput` and turns
//! each change into a parameterized SQL statement.  Inserts use `$n`
//! placeholders for every value; updates and deletes use the old tuple (when
//! present) as an `IS NOT DISTINCT FROM` key.  Truncates are issued as one
//! multi-table statement.
//!
//! Errors are classified into [`ConflictKind`] values:
//!
//! * `23505` - `unique_violation`
//! * `42P01` - `missing relation`
//! * `42703` - `missing column`
//!
//! [`OnError::Skip`] reports the conflict and keeps the stream running;
//! [`OnError::Stop`] turns it into [`ReplicationError::ApplyConflict`].

use std::collections::HashMap;
use std::time::Duration;

use rusty_client::{Client, ClientError, ClientOptions};
use rusty_wal::Lsn;

use crate::error::ReplicationError;
use crate::logical_client::{
    ApplyConflict, ApplyResult, ApplySink, ConflictKind, SinkChange, SinkColumn,
};
use crate::pgoutput::RelationMessage;

/// What to do when a change cannot be applied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnError {
    /// Report the conflict and continue with the next change.
    #[default]
    Skip,
    /// Abort the stream with [`ReplicationError::ApplyConflict`].
    Stop,
}

/// How [`ClientApplySink`] reacts to a failed statement.
///
/// Guarantees:
///
/// * [`ConflictStrategy::Error`] - the first conflict aborts the stream; no
///   later change is applied.
/// * [`ConflictStrategy::Skip`] - the conflict is counted and returned as
///   [`ApplyResult::Conflict`], and the stream continues.  The row is left
///   unchanged.
/// * [`ConflictStrategy::LastWriteWins`] - if the incoming transaction's
///   commit timestamp is newer than the last committed one, the statement is
///   retried once; otherwise the local row wins and the change is skipped.
///   Ties keep the local row.
/// * [`ConflictStrategy::Apply`] - the statement is retried at most `retries`
///   times with a linear backoff of `backoff * attempt`; after that the
///   conflict is returned and the stream continues.  Retries are only safe for
///   idempotent statements, which the generated `IS NOT DISTINCT FROM` keys
///   make the update and delete forms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConflictStrategy {
    /// Abort the stream on the first conflict.
    Error,
    /// Report the conflict and continue.
    #[default]
    Skip,
    /// Keep the newer origin commit; retry once when the incoming one wins.
    LastWriteWins,
    /// Retry with bounded linear backoff.
    Apply {
        /// Maximum number of retries.
        retries: u32,
        /// Base backoff; attempt `n` sleeps `backoff * n`.
        backoff: Duration,
    },
}

impl From<OnError> for ConflictStrategy {
    fn from(value: OnError) -> Self {
        match value {
            OnError::Skip => Self::Skip,
            OnError::Stop => Self::Error,
        }
    }
}

/// Counters reported by [`ClientApplySink::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientApplyStats {
    /// Statements the server accepted.
    pub applied: u64,
    /// Conflicts reported.
    pub conflicts: u64,
    /// Conflicts skipped because of [`OnError::Skip`].
    pub skipped: u64,
}

/// An [`ApplySink`] that executes changes against a PostgreSQL server.
pub struct ClientApplySink {
    client: Client,
    relations: HashMap<u32, RelationMessage>,
    strategy: ConflictStrategy,
    origin: Option<String>,
    applied_lsn: Lsn,
    stats: ClientApplyStats,
    current_commit_time: i64,
    last_applied_commit_time: i64,
}

impl ClientApplySink {
    /// Applies through an already connected client.
    pub fn new(client: Client, on_error: OnError) -> Self {
        Self::with_strategy(client, on_error.into())
    }

    /// Applies through a client with an explicit conflict strategy.
    pub fn with_strategy(client: Client, strategy: ConflictStrategy) -> Self {
        Self {
            client,
            relations: HashMap::new(),
            strategy,
            origin: None,
            applied_lsn: Lsn::ZERO,
            stats: ClientApplyStats::default(),
            current_commit_time: 0,
            last_applied_commit_time: 0,
        }
    }

    /// Connects with `options` and wraps the client.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Client`] when the connection fails.
    pub fn connect(options: ClientOptions, on_error: OnError) -> Result<Self, ReplicationError> {
        let client = Client::connect(options)
            .map_err(|error| ReplicationError::Client(error.to_string()))?;
        Ok(Self::new(client, on_error))
    }

    /// Sets the origin name recorded for this apply stream.
    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    /// The underlying client.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Mutable access to the underlying client.
    pub fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }

    /// The configured error policy.
    pub fn on_error(&self) -> OnError {
        match self.strategy {
            ConflictStrategy::Error => OnError::Stop,
            ConflictStrategy::Skip
            | ConflictStrategy::LastWriteWins
            | ConflictStrategy::Apply { .. } => OnError::Skip,
        }
    }

    /// The configured conflict strategy.
    pub fn strategy(&self) -> ConflictStrategy {
        self.strategy
    }

    /// The origin name, if any.
    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    /// Last commit LSN applied.
    pub fn applied_lsn(&self) -> Lsn {
        self.applied_lsn
    }

    /// Apply counters.
    pub fn stats(&self) -> ClientApplyStats {
        self.stats
    }

    /// A cached relation.
    pub fn cached_relation(&self, relation_id: u32) -> Option<&RelationMessage> {
        self.relations.get(&relation_id)
    }

    fn conflict(
        &mut self,
        relation_id: u32,
        kind: ConflictKind,
        reason: impl Into<String>,
    ) -> Result<ApplyResult, ReplicationError> {
        let reason = reason.into();
        self.stats.conflicts += 1;
        match self.strategy {
            ConflictStrategy::Error => Err(ReplicationError::ApplyConflict {
                relation_id,
                kind: kind.as_str().to_owned(),
                reason,
            }),
            ConflictStrategy::Skip
            | ConflictStrategy::LastWriteWins
            | ConflictStrategy::Apply { .. } => {
                self.stats.skipped += 1;
                Ok(ApplyResult::Conflict(ApplyConflict {
                    relation_id,
                    kind,
                    reason,
                }))
            }
        }
    }

    fn execute(
        &mut self,
        relation_id: u32,
        sql: &str,
        parameters: &[Option<String>],
    ) -> Result<ApplyResult, ReplicationError> {
        let borrowed: Vec<Option<&str>> = parameters.iter().map(|value| value.as_deref()).collect();
        let mut attempt = 0u32;
        loop {
            match self.client.execute(sql, &borrowed) {
                Ok(_) => {
                    self.stats.applied += 1;
                    return Ok(ApplyResult::Applied);
                }
                Err(ClientError::Db { code, message, .. }) => {
                    let kind = match code.as_str() {
                        "23505" => ConflictKind::UniqueViolation,
                        "42P01" => ConflictKind::MissingRelation,
                        "42703" => ConflictKind::MissingColumn,
                        _ => ConflictKind::Other,
                    };
                    let reason = format!("{code}: {message}");
                    match self.strategy {
                        ConflictStrategy::Error | ConflictStrategy::Skip => {
                            return self.conflict(relation_id, kind, reason);
                        }
                        ConflictStrategy::LastWriteWins => {
                            if attempt == 0
                                && self.current_commit_time > self.last_applied_commit_time
                            {
                                attempt += 1;
                                continue;
                            }
                            self.stats.conflicts += 1;
                            self.stats.skipped += 1;
                            return Ok(ApplyResult::Conflict(ApplyConflict {
                                relation_id,
                                kind,
                                reason: format!("{reason} (kept local row)"),
                            }));
                        }
                        ConflictStrategy::Apply { retries, backoff } => {
                            if attempt < retries {
                                attempt += 1;
                                let delay = backoff.checked_mul(attempt).unwrap_or(backoff);
                                std::thread::sleep(delay);
                                continue;
                            }
                            return self.conflict(relation_id, kind, reason);
                        }
                    }
                }
                Err(error) => return Err(ReplicationError::Client(error.to_string())),
            }
        }
    }

    fn apply_row_change(&mut self, change: &SinkChange) -> Result<ApplyResult, ReplicationError> {
        let (relation_id, old, new) = match change {
            SinkChange::Insert { relation_id, tuple } => (*relation_id, None, Some(tuple)),
            SinkChange::Update {
                relation_id,
                old,
                new,
            } => (*relation_id, old.as_ref(), Some(new)),
            SinkChange::Delete { relation_id, old } => (*relation_id, Some(old), None),
            SinkChange::Message { .. } | SinkChange::Sequence { .. } => {
                return self.apply_non_row_change(change);
            }
        };
        let Some(relation) = self.relations.get(&relation_id).cloned() else {
            return self.conflict(
                relation_id,
                ConflictKind::MissingRelation,
                "relation is not cached",
            );
        };
        let built = match (old, new) {
            (None, Some(new)) => build_insert(&relation, new),
            (old, Some(new)) => build_update(&relation, old, new),
            (Some(old), None) => build_delete(&relation, old),
            (None, None) => return Ok(ApplyResult::Applied),
        };
        let (sql, parameters) = match built {
            Ok(built) => built,
            Err(kind) => {
                return self.conflict(relation_id, kind, "tuple column is not in the relation");
            }
        };
        self.execute(relation_id, &sql, &parameters)
    }

    fn apply_non_row_change(
        &mut self,
        change: &SinkChange,
    ) -> Result<ApplyResult, ReplicationError> {
        match change {
            SinkChange::Message { .. } => Ok(ApplyResult::Applied),
            SinkChange::Sequence {
                sequence_id,
                last_value,
                ..
            } => {
                let parameters = vec![Some(sequence_id.to_string()), Some(last_value.to_string())];
                self.execute(
                    *sequence_id,
                    "SELECT setval($1::regclass, $2, true)",
                    &parameters,
                )
            }
            _ => Ok(ApplyResult::Applied),
        }
    }
}

impl ApplySink for ClientApplySink {
    fn relation(&mut self, relation: &RelationMessage) -> Result<(), ReplicationError> {
        self.relations
            .insert(relation.relation_id, relation.clone());
        Ok(())
    }

    fn apply(&mut self, change: &SinkChange) -> Result<ApplyResult, ReplicationError> {
        self.apply_row_change(change)
    }

    fn begin(&mut self, _xid: u32, commit_time: i64) -> Result<(), ReplicationError> {
        self.current_commit_time = commit_time;
        Ok(())
    }

    fn commit(&mut self, _xid: u32, commit_lsn: Lsn) -> Result<(), ReplicationError> {
        self.applied_lsn = self.applied_lsn.max(commit_lsn);
        self.last_applied_commit_time = self.current_commit_time;
        Ok(())
    }

    fn truncate(&mut self, relation_ids: &[u32]) -> Result<ApplyResult, ReplicationError> {
        if relation_ids.is_empty() {
            return Ok(ApplyResult::Applied);
        }
        let mut names = Vec::with_capacity(relation_ids.len());
        for relation_id in relation_ids {
            let Some(relation) = self.relations.get(relation_id) else {
                return self.conflict(
                    *relation_id,
                    ConflictKind::MissingRelation,
                    "relation is not cached",
                );
            };
            names.push(qualified_name(relation));
        }
        let sql = format!("TRUNCATE TABLE {}", names.join(", "));
        self.execute(relation_ids[0], &sql, &[])
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified_name(relation: &RelationMessage) -> String {
    format!(
        "{}.{}",
        quote_ident(&relation.namespace),
        quote_ident(&relation.name)
    )
}

fn check_column(relation: &RelationMessage, name: &str) -> Result<(), ConflictKind> {
    if relation.column_index(name).is_some() {
        Ok(())
    } else {
        Err(ConflictKind::MissingColumn)
    }
}

fn build_insert(
    relation: &RelationMessage,
    tuple: &[SinkColumn],
) -> Result<(String, Vec<Option<String>>), ConflictKind> {
    if tuple.is_empty() {
        return Err(ConflictKind::MissingColumn);
    }
    let mut columns = Vec::with_capacity(tuple.len());
    let mut placeholders = Vec::with_capacity(tuple.len());
    let mut parameters = Vec::with_capacity(tuple.len());
    for (index, column) in tuple.iter().enumerate() {
        check_column(relation, &column.name)?;
        columns.push(quote_ident(&column.name));
        placeholders.push(format!("${}", index + 1));
        parameters.push(column.value.clone());
    }
    Ok((
        format!(
            "INSERT INTO {} ({}) VALUES ({})",
            qualified_name(relation),
            columns.join(", "),
            placeholders.join(", ")
        ),
        parameters,
    ))
}

fn build_update(
    relation: &RelationMessage,
    old: Option<&Vec<SinkColumn>>,
    new: &[SinkColumn],
) -> Result<(String, Vec<Option<String>>), ConflictKind> {
    if new.is_empty() {
        return Err(ConflictKind::MissingColumn);
    }
    let mut parameters = Vec::new();
    let mut assignments = Vec::with_capacity(new.len());
    for column in new {
        check_column(relation, &column.name)?;
        parameters.push(column.value.clone());
        assignments.push(format!(
            "{} = ${}",
            quote_ident(&column.name),
            parameters.len()
        ));
    }
    let key: &[SinkColumn] = old.map_or(new, |tuple| tuple.as_slice());
    let mut conditions = Vec::with_capacity(key.len());
    for column in key {
        check_column(relation, &column.name)?;
        parameters.push(column.value.clone());
        conditions.push(format!(
            "{} IS NOT DISTINCT FROM ${}",
            quote_ident(&column.name),
            parameters.len()
        ));
    }
    Ok((
        format!(
            "UPDATE {} SET {} WHERE {}",
            qualified_name(relation),
            assignments.join(", "),
            conditions.join(" AND ")
        ),
        parameters,
    ))
}

fn build_delete(
    relation: &RelationMessage,
    old: &[SinkColumn],
) -> Result<(String, Vec<Option<String>>), ConflictKind> {
    if old.is_empty() {
        return Err(ConflictKind::MissingColumn);
    }
    let mut parameters = Vec::with_capacity(old.len());
    let mut conditions = Vec::with_capacity(old.len());
    for column in old {
        check_column(relation, &column.name)?;
        parameters.push(column.value.clone());
        conditions.push(format!(
            "{} IS NOT DISTINCT FROM ${}",
            quote_ident(&column.name),
            parameters.len()
        ));
    }
    Ok((
        format!(
            "DELETE FROM {} WHERE {}",
            qualified_name(relation),
            conditions.join(" AND ")
        ),
        parameters,
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use rusty_client::{Client, ClientOptions, SslMode};
    use rusty_pgwire::{
        ErrorFields, FrontendMessage, StartupRequest, TransactionStatus, authentication_ok,
        bind_complete, command_complete, error_response, no_data, parse_complete,
        read_frontend_message, read_startup, ready_for_query,
    };
    use rusty_wal::Lsn;

    use super::{ClientApplySink, ConflictStrategy, OnError, SinkChange};
    use crate::logical_client::{ApplyResult, ApplySink, ConflictKind, SinkColumn};
    use crate::pgoutput::{RelationColumn, RelationMessage};

    const RELATION_ID: u32 = 16_384;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Executed {
        sql: String,
        parameters: Vec<Option<String>>,
    }

    struct MockServer {
        port: u16,
        executed: Arc<Mutex<Vec<Executed>>>,
        shutdown: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockServer {
        fn start() -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let executed = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&executed);
            let shutdown = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&shutdown);
            let handle = std::thread::spawn(move || serve(listener, log, stop));
            Self {
                port,
                executed,
                shutdown,
                handle: Some(handle),
            }
        }

        fn client(&self) -> Client {
            Client::connect(
                ClientOptions::new("test")
                    .with_host("127.0.0.1")
                    .with_port(self.port)
                    .with_database("test")
                    .with_sslmode(SslMode::Disable),
            )
            .unwrap()
        }

        fn executed(&self) -> Vec<Executed> {
            self.executed.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve(
        listener: TcpListener,
        executed: Arc<Mutex<Vec<Executed>>>,
        shutdown: Arc<AtomicBool>,
    ) {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        match read_startup(&mut stream).unwrap() {
            StartupRequest::Startup { .. } => {}
            other => panic!("unexpected startup request: {other:?}"),
        }
        stream.write_all(&authentication_ok()).unwrap();
        stream
            .write_all(&ready_for_query(TransactionStatus::Idle))
            .unwrap();

        let mut current_sql = String::new();
        loop {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let message = match read_frontend_message(&mut stream) {
                Ok(message) => message,
                Err(rusty_pgwire::PgWireError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            match message {
                FrontendMessage::Parse(message) => {
                    current_sql = message.query;
                    stream.write_all(&parse_complete()).unwrap();
                }
                FrontendMessage::Bind(message) => {
                    let parameters: Vec<Option<String>> = message
                        .parameters
                        .into_iter()
                        .map(|value| {
                            value.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                        })
                        .collect();
                    executed.lock().unwrap().push(Executed {
                        sql: current_sql.clone(),
                        parameters,
                    });
                    stream.write_all(&bind_complete()).unwrap();
                }
                FrontendMessage::Describe(_) => {
                    stream.write_all(&no_data()).unwrap();
                }
                FrontendMessage::Execute(_) => {
                    if current_sql.contains("conflict") {
                        stream
                            .write_all(&error_response(&ErrorFields::new(
                                "ERROR",
                                "23505",
                                "duplicate key value violates unique constraint",
                            )))
                            .unwrap();
                    } else {
                        stream.write_all(&command_complete("OK")).unwrap();
                    }
                }
                FrontendMessage::Sync => {
                    stream
                        .write_all(&ready_for_query(TransactionStatus::Idle))
                        .unwrap();
                }
                FrontendMessage::Terminate => break,
                _ => {}
            }
        }
    }

    fn parse_bind(payload: &[u8]) -> Vec<Option<String>> {
        let mut cursor = payload;
        let _portal = take_cstr(&mut cursor);
        let _statement = take_cstr(&mut cursor);
        let formats = take_i16(&mut cursor);
        for _ in 0..formats {
            take_bytes(&mut cursor, 2);
        }
        let count = take_i16(&mut cursor);
        let mut parameters = Vec::new();
        for _ in 0..count {
            let len = take_i32(&mut cursor);
            if len < 0 {
                parameters.push(None);
            } else {
                let bytes = take_bytes(&mut cursor, len as usize);
                parameters.push(Some(String::from_utf8_lossy(bytes).into_owned()));
            }
        }
        parameters
    }

    fn take_cstr<'a>(cursor: &mut &'a [u8]) -> &'a [u8] {
        let end = cursor.iter().position(|&byte| byte == 0).unwrap();
        let (head, tail) = cursor.split_at(end);
        *cursor = &tail[1..];
        head
    }

    fn take_bytes<'a>(cursor: &mut &'a [u8], len: usize) -> &'a [u8] {
        let (head, tail) = cursor.split_at(len);
        *cursor = tail;
        head
    }

    fn take_i16(cursor: &mut &[u8]) -> i16 {
        let bytes = take_bytes(cursor, 2);
        i16::from_be_bytes([bytes[0], bytes[1]])
    }

    fn take_i32(cursor: &mut &[u8]) -> i32 {
        let bytes = take_bytes(cursor, 4);
        i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    fn relation(name: &str) -> RelationMessage {
        relation_with_id(RELATION_ID, name)
    }

    fn relation_with_id(relation_id: u32, name: &str) -> RelationMessage {
        RelationMessage {
            relation_id,
            namespace: "public".to_owned(),
            name: name.to_owned(),
            replica_identity: b'd',
            columns: vec![
                RelationColumn {
                    flags: 1,
                    name: "id".to_owned(),
                    type_oid: 23,
                    type_modifier: -1,
                },
                RelationColumn {
                    flags: 0,
                    name: "name".to_owned(),
                    type_oid: 25,
                    type_modifier: -1,
                },
            ],
        }
    }

    fn column(name: &str, value: Option<&str>) -> SinkColumn {
        SinkColumn {
            name: name.to_owned(),
            value: value.map(str::to_owned),
        }
    }

    struct Harness {
        sink: ClientApplySink,
        server: MockServer,
    }

    fn harness(tag: &str, on_error: OnError, table: &str) -> Harness {
        let _ = tag;
        let server = MockServer::start();
        let client = server.client();
        let mut sink = ClientApplySink::new(client, on_error);
        sink.relation(&relation(table)).unwrap();
        Harness { server, sink }
    }

    #[test]
    fn insert_is_parameterized() {
        let mut harness = harness("insert", OnError::Skip, "items");
        let result = harness
            .sink
            .apply(&SinkChange::Insert {
                relation_id: RELATION_ID,
                tuple: vec![column("id", Some("1")), column("name", Some("widget"))],
            })
            .unwrap();
        assert_eq!(result, ApplyResult::Applied);
        let executed = harness.server.executed();
        assert_eq!(
            executed[0].sql,
            "INSERT INTO \"public\".\"items\" (\"id\", \"name\") VALUES ($1, $2)"
        );
        assert_eq!(
            executed[0].parameters,
            [Some("1".to_owned()), Some("widget".to_owned())]
        );
        assert_eq!(harness.sink.stats().applied, 1);
    }

    #[test]
    fn update_uses_the_old_tuple_as_key() {
        let mut harness = harness("update", OnError::Skip, "items");
        harness
            .sink
            .apply(&SinkChange::Update {
                relation_id: RELATION_ID,
                old: Some(vec![column("id", Some("1")), column("name", Some("old"))]),
                new: vec![column("id", Some("1")), column("name", Some("new"))],
            })
            .unwrap();
        let executed = harness.server.executed();
        assert_eq!(
            executed[0].sql,
            "UPDATE \"public\".\"items\" SET \"id\" = $1, \"name\" = $2 \
             WHERE \"id\" IS NOT DISTINCT FROM $3 AND \"name\" IS NOT DISTINCT FROM $4"
        );
        assert_eq!(
            executed[0].parameters,
            [
                Some("1".to_owned()),
                Some("new".to_owned()),
                Some("1".to_owned()),
                Some("old".to_owned()),
            ]
        );
    }

    #[test]
    fn delete_uses_the_old_tuple() {
        let mut harness = harness("delete", OnError::Skip, "items");
        harness
            .sink
            .apply(&SinkChange::Delete {
                relation_id: RELATION_ID,
                old: vec![column("id", Some("1")), column("name", None)],
            })
            .unwrap();
        let executed = harness.server.executed();
        assert_eq!(
            executed[0].sql,
            "DELETE FROM \"public\".\"items\" WHERE \"id\" IS NOT DISTINCT FROM $1 \
             AND \"name\" IS NOT DISTINCT FROM $2"
        );
        assert_eq!(executed[0].parameters, [Some("1".to_owned()), None]);
    }

    #[test]
    fn truncate_quotes_every_relation() {
        let mut harness = harness("truncate", OnError::Skip, "items");
        let result = harness.sink.truncate(&[RELATION_ID]).unwrap();
        assert_eq!(result, ApplyResult::Applied);
        let executed = harness.server.executed();
        assert_eq!(executed[0].sql, "TRUNCATE TABLE \"public\".\"items\"");
        assert!(executed[0].parameters.is_empty());
    }

    #[test]
    fn unique_violation_is_skipped_by_default() {
        let mut harness = harness("unique_skip", OnError::Skip, "conflict_items");
        let result = harness
            .sink
            .apply(&SinkChange::Insert {
                relation_id: RELATION_ID,
                tuple: vec![column("id", Some("1")), column("name", Some("a"))],
            })
            .unwrap();
        match result {
            ApplyResult::Conflict(conflict) => {
                assert_eq!(conflict.kind, ConflictKind::UniqueViolation);
                assert!(conflict.reason.contains("23505"));
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(harness.sink.stats().conflicts, 1);
        assert_eq!(harness.sink.stats().skipped, 1);

        // The stream keeps going after the conflict, on another relation.
        harness
            .sink
            .relation(&relation_with_id(RELATION_ID + 1, "items"))
            .unwrap();
        let result = harness
            .sink
            .apply(&SinkChange::Insert {
                relation_id: RELATION_ID + 1,
                tuple: vec![column("id", Some("2")), column("name", Some("b"))],
            })
            .unwrap();
        assert_eq!(result, ApplyResult::Applied);
        assert_eq!(harness.server.executed().len(), 2);
    }

    #[test]
    fn unique_violation_stops_when_configured() {
        let mut harness = harness("unique_stop", OnError::Stop, "conflict_items");
        let error = harness
            .sink
            .apply(&SinkChange::Insert {
                relation_id: RELATION_ID,
                tuple: vec![column("id", Some("1")), column("name", Some("a"))],
            })
            .unwrap_err();
        match error {
            crate::error::ReplicationError::ApplyConflict { kind, .. } => {
                assert_eq!(kind, "unique_violation");
            }
            other => panic!("expected apply conflict, got {other:?}"),
        }
    }

    #[test]
    fn missing_relation_is_reported() {
        let server = MockServer::start();
        let mut sink = ClientApplySink::new(server.client(), OnError::Skip);
        let result = sink
            .apply(&SinkChange::Insert {
                relation_id: 999,
                tuple: vec![column("id", Some("1"))],
            })
            .unwrap();
        match result {
            ApplyResult::Conflict(conflict) => {
                assert_eq!(conflict.kind, ConflictKind::MissingRelation);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert!(server.executed().is_empty());
    }

    #[test]
    fn missing_column_is_reported() {
        let mut harness = harness("missing_column", OnError::Skip, "items");
        let result = harness
            .sink
            .apply(&SinkChange::Insert {
                relation_id: RELATION_ID,
                tuple: vec![column("id", Some("1")), column("nope", Some("x"))],
            })
            .unwrap();
        match result {
            ApplyResult::Conflict(conflict) => {
                assert_eq!(conflict.kind, ConflictKind::MissingColumn);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert!(harness.server.executed().is_empty());
    }

    #[test]
    fn commit_tracks_the_applied_lsn() {
        let mut harness = harness("commit_lsn", OnError::Skip, "items");
        harness.sink.commit(7, Lsn::new(0x1234)).unwrap();
        assert_eq!(harness.sink.applied_lsn(), Lsn::new(0x1234));
        harness.sink.commit(8, Lsn::new(0x1000)).unwrap();
        assert_eq!(harness.sink.applied_lsn(), Lsn::new(0x1234));
    }

    #[test]
    fn logical_messages_need_no_sql() {
        let mut harness = harness("message", OnError::Skip, "items");
        let result = harness
            .sink
            .apply(&SinkChange::Message {
                prefix: "audit".to_owned(),
                content: b"hello".to_vec(),
            })
            .unwrap();
        assert_eq!(result, ApplyResult::Applied);
        assert!(harness.server.executed().is_empty());
    }

    #[test]
    fn origin_is_recorded() {
        let server = MockServer::start();
        let sink = ClientApplySink::new(server.client(), OnError::Skip).with_origin("node-a");
        assert_eq!(sink.origin(), Some("node-a"));
        assert_eq!(sink.on_error(), OnError::Skip);
    }

    fn conflict_insert() -> SinkChange {
        SinkChange::Insert {
            relation_id: RELATION_ID,
            tuple: vec![column("id", Some("1")), column("name", Some("a"))],
        }
    }

    #[test]
    fn last_write_wins_keeps_the_newer_local_row() {
        let server = MockServer::start();
        let mut sink =
            ClientApplySink::with_strategy(server.client(), ConflictStrategy::LastWriteWins);
        sink.relation(&relation("conflict_items")).unwrap();
        sink.begin(1, 100).unwrap();
        sink.commit(1, Lsn::new(1)).unwrap();

        sink.begin(2, 50).unwrap();
        let result = sink.apply(&conflict_insert()).unwrap();
        assert!(matches!(result, ApplyResult::Conflict(_)));
        // The older origin did not get a retry.
        assert_eq!(server.executed().len(), 1);
    }

    #[test]
    fn last_write_wins_retries_a_newer_origin_once() {
        let server = MockServer::start();
        let mut sink =
            ClientApplySink::with_strategy(server.client(), ConflictStrategy::LastWriteWins);
        sink.relation(&relation("conflict_items")).unwrap();
        sink.begin(1, 100).unwrap();
        sink.commit(1, Lsn::new(1)).unwrap();

        sink.begin(2, 150).unwrap();
        let result = sink.apply(&conflict_insert()).unwrap();
        assert!(matches!(result, ApplyResult::Conflict(_)));
        // One initial attempt plus one retry.
        assert_eq!(server.executed().len(), 2);
    }

    #[test]
    fn apply_strategy_retries_with_backoff() {
        let server = MockServer::start();
        let mut sink = ClientApplySink::with_strategy(
            server.client(),
            ConflictStrategy::Apply {
                retries: 2,
                backoff: Duration::from_millis(1),
            },
        );
        sink.relation(&relation("conflict_items")).unwrap();
        let result = sink.apply(&conflict_insert()).unwrap();
        assert!(matches!(result, ApplyResult::Conflict(_)));
        assert_eq!(server.executed().len(), 3);
        assert_eq!(sink.stats().conflicts, 1);
    }

    #[test]
    fn sequence_changes_use_setval() {
        let mut harness = harness("sequence", OnError::Skip, "items");
        let result = harness
            .sink
            .apply(&SinkChange::Sequence {
                sequence_id: 42,
                transaction_state: 1,
                last_value: 100,
                increment: 1,
                max_value: 1000,
                min_value: 1,
                cache: 5,
            })
            .unwrap();
        assert_eq!(result, ApplyResult::Applied);
        let executed = harness.server.executed();
        assert_eq!(executed[0].sql, "SELECT setval($1::regclass, $2, true)");
        assert_eq!(
            executed[0].parameters,
            [Some("42".to_owned()), Some("100".to_owned())]
        );
    }
}
