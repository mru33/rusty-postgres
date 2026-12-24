//! The `pg_dumpall` binary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use rusty_client::{Client, ClientOptions};
use rusty_dump::DumpError;
use rusty_dump::archive::ArchiveEntry;
use rusty_dump::cli::{ConnectionOptions, ConnectionParams};
use rusty_dump::discover::Snapshot;
use rusty_dump::emit::{self, DataItem, DumpPlan, RenderOptions};
use rusty_dump::globals::{self, DatabaseGlobals, GlobalsOptions, Membership, Role, Tablespace};
use rusty_dump::quote::{parse_acl, quote_ident, quote_literal};
use rusty_dump::stream::{self, DataMode, PlainWriter};

const HELP: &str = "\
Usage: pg_dumpall [OPTION]...

pg_dumpall backs up a whole Rusty PostgreSQL cluster: roles, tablespaces,
database settings and every database's contents.

Options:
  -h, --host=HOSTNAME       database server host or socket directory
  -p, --port=PORT           database server port (default: 5432)
  -U, --username=USERNAME   database user name
  -d, --dbname=DBNAME       database to connect to for the globals
  -f, --file=FILENAME       output file (default: standard output)
      --role=ROLENAME       SET ROLE after connecting
  -g, --globals-only        dump roles, tablespaces and database settings only
  -r, --roles-only          dump roles only
  -t, --tablespaces-only    dump tablespaces only
  -c, --clean               emit drop statements first
      --if-exists           add IF EXISTS to drop statements
      --no-role-passwords   do not emit role password verifiers
  -O, --no-owner            do not emit owner changes
  -x, --no-acl              do not emit privilege changes
      --no-tablespaces      do not dump tablespaces
      --no-comments         do not dump comments
      --no-publications     do not dump publications
      --no-subscriptions    do not dump subscriptions
      --help                show this help, then exit
      --version             output version information, then exit

Every non-template database is dumped in turn with the same pipeline as
pg_dump, preceded by a database creation and a connection switch.
";

#[derive(Clone, Debug, Default)]
struct Options {
    connection: ConnectionOptions,
    file: Option<PathBuf>,
    globals_only: bool,
    roles_only: bool,
    tablespaces_only: bool,
    clean: bool,
    if_exists: bool,
    no_role_passwords: bool,
    no_owner: bool,
    no_acl: bool,
    no_tablespaces: bool,
    no_comments: bool,
    no_publications: bool,
    no_subscriptions: bool,
    help: bool,
    version: bool,
}

impl Options {
    fn parse_from(arguments: Vec<String>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut index = 0;
        while index < arguments.len() {
            let argument = arguments[index].clone();
            index += 1;
            match argument.as_str() {
                "--" => break,
                "--help" => options.help = true,
                "--version" => options.version = true,
                "--globals-only" => options.globals_only = true,
                "--roles-only" => options.roles_only = true,
                "--tablespaces-only" => options.tablespaces_only = true,
                "--clean" => options.clean = true,
                "--if-exists" => options.if_exists = true,
                "--no-role-passwords" => options.no_role_passwords = true,
                "--no-owner" => options.no_owner = true,
                "--no-acl" => options.no_acl = true,
                "--no-tablespaces" => options.no_tablespaces = true,
                "--no-comments" => options.no_comments = true,
                "--no-publications" => options.no_publications = true,
                "--no-subscriptions" => options.no_subscriptions = true,
                _ if argument.starts_with("--") => {
                    let (name, inline) = match argument[2..].split_once('=') {
                        Some((name, value)) => (name, Some(value.to_owned())),
                        None => (&argument[2..], None),
                    };
                    let mut value = || -> Result<String, String> {
                        match inline.clone() {
                            Some(value) => Ok(value),
                            None => {
                                let value = arguments.get(index).cloned().ok_or_else(|| {
                                    format!("option '--{name}' requires an argument")
                                })?;
                                index += 1;
                                Ok(value)
                            }
                        }
                    };
                    match name {
                        "host" => options.connection.host = Some(value()?),
                        "port" => {
                            let port = value()?;
                            options.connection.port =
                                Some(port.parse().map_err(|_| format!("invalid port '{port}'"))?);
                        }
                        "username" => options.connection.user = Some(value()?),
                        "dbname" => options.connection.database = Some(value()?),
                        "role" => options.connection.role = Some(value()?),
                        "file" => options.file = Some(PathBuf::from(value()?)),
                        other => return Err(format!("unrecognized option '--{other}'")),
                    }
                }
                _ if argument.starts_with('-') && argument.len() > 1 => {
                    let mut chars = argument[1..].chars();
                    while let Some(flag) = chars.next() {
                        match flag {
                            'g' => options.globals_only = true,
                            'r' => options.roles_only = true,
                            't' => options.tablespaces_only = true,
                            'c' => options.clean = true,
                            'O' => options.no_owner = true,
                            'x' => options.no_acl = true,
                            'h' | 'p' | 'U' | 'd' | 'f' => {
                                let attached: String = chars.by_ref().collect();
                                let value = if attached.is_empty() {
                                    let value = arguments.get(index).cloned().ok_or_else(|| {
                                        format!("option '-{flag}' requires an argument")
                                    })?;
                                    index += 1;
                                    value
                                } else {
                                    attached
                                };
                                match flag {
                                    'h' => options.connection.host = Some(value),
                                    'p' => {
                                        options.connection.port = Some(
                                            value
                                                .parse()
                                                .map_err(|_| format!("invalid port '{value}'"))?,
                                        )
                                    }
                                    'U' => options.connection.user = Some(value),
                                    'd' => options.connection.database = Some(value),
                                    'f' => options.file = Some(PathBuf::from(value)),
                                    _ => unreachable!(),
                                }
                            }
                            other => return Err(format!("unrecognized option '-{other}'")),
                        }
                    }
                }
                other => return Err(format!("unexpected argument '{other}'")),
            }
        }
        if options.if_exists && !options.clean {
            return Err("option --if-exists requires --clean".to_owned());
        }
        if options.roles_only && options.tablespaces_only {
            return Err(
                "options --roles-only and --tablespaces-only cannot be combined".to_owned(),
            );
        }
        Ok(options)
    }

    fn wants_roles(&self) -> bool {
        !self.tablespaces_only
    }

    fn wants_tablespaces(&self) -> bool {
        !self.roles_only
    }

    fn only_globals(&self) -> bool {
        self.globals_only || self.roles_only || self.tablespaces_only
    }
}

fn main() -> ExitCode {
    let options = match Options::parse_from(std::env::args().skip(1).collect()) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("pg_dumpall: error: {error}");
            eprintln!("Try \"pg_dumpall --help\" for more information.");
            return ExitCode::from(1);
        }
    };
    if options.help {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if options.version {
        println!(
            "pg_dumpall (Rusty PostgreSQL) {}",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pg_dumpall: error: {error}");
            if let Some(code) = error.sqlstate() {
                eprintln!("pg_dumpall: SQLSTATE {code}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(options: &Options) -> Result<(), DumpError> {
    let params = options.connection.resolve(|name| std::env::var(name).ok());
    let mut admin = Client::connect(client_options(&params, "pg_dumpall"))?;
    if let Some(sql) = params.role_sql() {
        admin.simple_query(&sql)?;
    }

    let roles = if options.wants_roles() {
        read_roles(&mut admin)?
    } else {
        Vec::new()
    };
    let memberships = if options.wants_roles() {
        read_memberships(&mut admin)?
    } else {
        Vec::new()
    };
    let tablespaces = if options.wants_tablespaces()
        && !options.no_tablespaces
        && has_relation(&mut admin, "pg_tablespace")?
    {
        read_tablespaces(&mut admin)?
    } else {
        Vec::new()
    };
    let mut databases = read_databases(&mut admin)?;
    if has_relation(&mut admin, "pg_db_role_setting")? {
        attach_database_settings(&mut admin, &mut databases)?;
    }
    let mut names = globals::database_names(databases.iter().map(|database| {
        (
            database.name.clone(),
            database.allow_connections,
            database.is_template,
        )
    }));
    if names.is_empty() && !options.only_globals() {
        // Servers that do not expose pg_database rows: dump the database the
        // command connected to.
        names.push(params.database.clone());
        if !databases
            .iter()
            .any(|database| database.name == params.database)
        {
            databases.push(DatabaseRow {
                name: params.database.clone(),
                allow_connections: true,
                is_template: false,
                encoding: "UTF8".to_owned(),
                owner: String::new(),
                acl: Vec::new(),
                settings: Vec::new(),
            });
        }
    }

    let mut out: Box<dyn Write> = match &options.file {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    };

    let globals_options = GlobalsOptions {
        clean: options.clean,
        if_exists: options.if_exists,
        include_passwords: !options.no_role_passwords,
        no_owner: options.no_owner,
        no_acl: options.no_acl,
    };
    let database_globals: Vec<DatabaseGlobals> = if options.only_globals() {
        databases
            .iter()
            .map(|database| database.globals())
            .collect()
    } else {
        Vec::new()
    };
    let globals_sql = globals::render_globals(
        &roles,
        &memberships,
        &tablespaces,
        &database_globals,
        &globals_options,
    )?;
    out.write_all(globals_sql.as_bytes())?;

    if options.only_globals() {
        out.flush()?;
        return Ok(());
    }

    for name in names {
        let Some(database) = databases.iter().find(|database| database.name == name) else {
            continue;
        };
        let maintenance = name == params.database;
        if options.clean && !maintenance {
            out.write_all(
                if options.if_exists {
                    format!("DROP DATABASE IF EXISTS {};\n", quote_ident(&name))
                } else {
                    format!("DROP DATABASE {};\n", quote_ident(&name))
                }
                .as_bytes(),
            )?;
        }
        if !maintenance {
            out.write_all(database.globals().create_sql().as_bytes())?;
        }
        out.write_all(
            database
                .globals()
                .alter_sql(options.no_owner, options.no_acl)?
                .as_bytes(),
        )?;
        out.write_all(database.globals().connect_sql().as_bytes())?;

        let mut database_params = params.clone();
        database_params.database = name.clone();
        let mut client = Client::connect(client_options(&database_params, "pg_dumpall"))?;
        if let Some(sql) = database_params.role_sql() {
            client.simple_query(&sql)?;
        }
        let mut snapshot = Snapshot::begin_in(client, &name)?;
        let catalog = snapshot.discover()?;
        let render = RenderOptions {
            schema_only: false,
            data_only: false,
            inserts: false,
            column_inserts: false,
            on_conflict_do_nothing: false,
            rows_per_insert: None,
            no_owner: options.no_owner,
            no_acl: options.no_acl,
            clean: options.clean && maintenance,
            if_exists: options.if_exists,
            create: false,
            tables: Vec::new(),
            schemas: Vec::new(),
            exclude_tables: Vec::new(),
            exclude_table_data: Vec::new(),
            exclude_schemas: Vec::new(),
            no_security_labels: false,
            filter_rules: Vec::new(),
            quote_all_identifiers: false,
            encoding: None,
        };
        let plan = filter_plan(emit::plan_dump(&catalog, &render), options);
        let drops = if render.clean {
            plan.drops(render.if_exists).into_iter().cloned().collect()
        } else {
            Vec::new()
        };
        let mut writer = PlainWriter::new(&mut out, render.clone(), drops);
        stream::stream_dump(&plan, &mut snapshot, &mut writer, &DataMode::from(&render))?;
        snapshot.finish()?;
    }
    out.flush()?;
    Ok(())
}

fn filter_plan(mut plan: DumpPlan, options: &Options) -> DumpPlan {
    let keep = |entry: &ArchiveEntry| {
        !(options.no_comments && entry.kind == rusty_dump::archive::EntryKind::Comment)
            && !(options.no_publications
                && entry.kind == rusty_dump::archive::EntryKind::Publication)
            && !(options.no_subscriptions
                && entry.kind == rusty_dump::archive::EntryKind::Subscription)
    };
    plan.pre_data.retain(keep);
    plan.post_data.retain(keep);
    plan.data.retain(|item| match item {
        DataItem::Sql(entry) => keep(entry),
        DataItem::Table(_) => true,
    });
    plan
}

fn client_options(params: &ConnectionParams, application: &str) -> ClientOptions {
    let mut options = ClientOptions::new(&params.user)
        .with_host(&params.host)
        .with_port(params.port)
        .with_database(&params.database)
        .with_application_name(application);
    if let Some(password) = &params.password {
        options = options.with_password(password);
    }
    options
}

struct DatabaseRow {
    name: String,
    allow_connections: bool,
    is_template: bool,
    encoding: String,
    owner: String,
    acl: Vec<String>,
    settings: Vec<String>,
}

impl DatabaseRow {
    fn globals(&self) -> DatabaseGlobals {
        DatabaseGlobals {
            name: self.name.clone(),
            encoding: self.encoding.clone(),
            owner: self.owner.clone(),
            acl: self.acl.clone(),
            settings: self.settings.clone(),
        }
    }
}

fn read_roles(client: &mut Client) -> Result<Vec<Role>, DumpError> {
    let result = one_result(
        client,
        "SELECT rolname::text AS \"name\", rolsuper AS \"superuser\", rolinherit AS \"inherit\",
                rolcreaterole AS \"create_role\", rolcreatedb AS \"create_db\",
                rolcanlogin AS \"can_login\", rolreplication AS \"replication\",
                rolbypassrls AS \"bypass_rls\", rolconnlimit AS \"connection_limit\",
                rolpassword AS \"password\"
         FROM pg_catalog.pg_authid
         ORDER BY rolname::text",
    )?;
    Ok(result
        .rows
        .iter()
        .filter(|row| !text(row, 0).starts_with("pg_"))
        .map(|row| Role {
            name: text(row, 0),
            superuser: boolean(row, 1),
            inherit: boolean(row, 2),
            create_role: boolean(row, 3),
            create_db: boolean(row, 4),
            can_login: boolean(row, 5),
            replication: boolean(row, 6),
            bypass_rls: boolean(row, 7),
            connection_limit: text(row, 8).parse().unwrap_or(0),
            password: optional(row, 9),
        })
        .collect())
}

fn read_memberships(client: &mut Client) -> Result<Vec<Membership>, DumpError> {
    let result = one_result(
        client,
        "SELECT granted.rolname::text AS \"role\", member.rolname::text AS \"member\",
                am.admin_option AS \"admin\"
         FROM pg_catalog.pg_auth_members am
         JOIN pg_catalog.pg_authid granted ON granted.oid = am.roleid
         JOIN pg_catalog.pg_authid member ON member.oid = am.member
         ORDER BY granted.rolname::text, member.rolname::text",
    )?;
    Ok(result
        .rows
        .iter()
        .filter(|row| !text(row, 0).starts_with("pg_") && !text(row, 1).starts_with("pg_"))
        .map(|row| Membership {
            role: text(row, 0),
            member: text(row, 1),
            admin: boolean(row, 2),
        })
        .collect())
}

fn read_tablespaces(client: &mut Client) -> Result<Vec<Tablespace>, DumpError> {
    let result = one_result(
        client,
        "SELECT t.spcname::text AS \"name\", coalesce(u.rolname::text, '') AS \"owner\",
                coalesce(pg_tablespace_location(t.oid), '') AS \"location\",
                coalesce(array_to_string(t.spcoptions, ', '), '') AS \"options\"
         FROM pg_catalog.pg_tablespace t
         LEFT JOIN pg_catalog.pg_authid u ON u.oid = t.spcowner
         ORDER BY t.spcname::text",
    )?;
    Ok(result
        .rows
        .iter()
        .filter_map(|row| {
            let name = text(row, 0);
            let location = text(row, 2);
            if matches!(name.as_str(), "pg_default" | "pg_global") || location.is_empty() {
                return None;
            }
            Some(Tablespace {
                name,
                owner: text(row, 1),
                location,
                options: text(row, 3)
                    .split(',')
                    .map(str::trim)
                    .filter(|option| !option.is_empty())
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect())
}

fn read_databases(client: &mut Client) -> Result<Vec<DatabaseRow>, DumpError> {
    let result = one_result(
        client,
        "SELECT d.datname::text AS \"name\", d.datallowconn AS \"allow_connections\",
                d.datistemplate AS \"is_template\", d.encoding AS \"encoding_code\",
                coalesce(u.rolname::text, '') AS \"owner\", d.datacl AS \"acl\"
         FROM pg_catalog.pg_database d
         LEFT JOIN pg_catalog.pg_authid u ON u.oid = d.datdba
         ORDER BY d.datname::text",
    )?;
    Ok(result
        .rows
        .iter()
        .map(|row| DatabaseRow {
            name: text(row, 0),
            allow_connections: boolean(row, 1),
            is_template: boolean(row, 2),
            encoding: encoding_name(text(row, 3).parse().unwrap_or(0)),
            owner: text(row, 4),
            acl: parse_acl(&text(row, 5)),
            settings: Vec::new(),
        })
        .collect())
}

fn attach_database_settings(
    client: &mut Client,
    databases: &mut [DatabaseRow],
) -> Result<(), DumpError> {
    let result = one_result(
        client,
        "SELECT d.datname::text AS \"name\", array_to_string(s.setconfig, E'\n') AS \"settings\"
         FROM pg_catalog.pg_db_role_setting s
         JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase
         WHERE s.setrole = 0
         ORDER BY d.datname::text",
    )?;
    for row in &result.rows {
        let name = text(row, 0);
        if let Some(database) = databases.iter_mut().find(|database| database.name == name) {
            database.settings = text(row, 1)
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    Ok(())
}

fn has_relation(client: &mut Client, name: &str) -> Result<bool, DumpError> {
    let result = one_result(
        client,
        &format!(
            "SELECT count(*) AS \"n\" FROM pg_catalog.pg_class WHERE relname::text = {}",
            quote_literal(name)
        ),
    )?;
    let count: i64 = result
        .rows
        .first()
        .map(|row| text(row, 0).parse().unwrap_or(0))
        .unwrap_or(0);
    Ok(count > 0)
}

fn one_result(client: &mut Client, sql: &str) -> Result<rusty_client::QueryResult, DumpError> {
    let results = client.simple_query(sql)?;
    results
        .into_iter()
        .last()
        .ok_or_else(|| DumpError::Catalog("query returned no result".to_owned()))
}

fn text(row: &[Option<Vec<u8>>], index: usize) -> String {
    row.get(index)
        .and_then(|value| value.as_deref())
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default()
}

fn optional(row: &[Option<Vec<u8>>], index: usize) -> Option<String> {
    row.get(index)
        .and_then(|value| value.as_deref())
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
}

fn boolean(row: &[Option<Vec<u8>>], index: usize) -> bool {
    matches!(text(row, index).as_str(), "t" | "true")
}

fn encoding_name(code: i64) -> String {
    match code {
        0 => "SQL_ASCII".to_owned(),
        6 => "UTF8".to_owned(),
        8 => "LATIN1".to_owned(),
        other => format!("ENCODING_{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Options, String> {
        Options::parse_from(
            arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
        )
    }

    #[test]
    fn selection_flags_are_parsed() {
        let options = parse(&["-g"]).unwrap();
        assert!(options.globals_only);
        assert!(options.only_globals());
        let options = parse(&["--roles-only"]).unwrap();
        assert!(options.roles_only);
        assert!(options.wants_roles());
        assert!(!options.wants_tablespaces());
        let options = parse(&["-t"]).unwrap();
        assert!(options.tablespaces_only);
        assert!(options.wants_tablespaces());
        assert!(!options.wants_roles());
    }

    #[test]
    fn attached_short_values_are_parsed() {
        let options = parse(&["-h127.0.0.1", "-p6000", "-Ualice", "-dapp", "-fout.sql"]).unwrap();
        assert_eq!(options.connection.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(options.connection.port, Some(6000));
        assert_eq!(options.connection.user.as_deref(), Some("alice"));
        assert_eq!(options.connection.database.as_deref(), Some("app"));
        assert_eq!(options.file, Some(PathBuf::from("out.sql")));
    }

    #[test]
    fn long_options_with_values_are_parsed() {
        let options = parse(&[
            "--host=127.0.0.1",
            "--port=6000",
            "--no-role-passwords",
            "--clean",
            "--if-exists",
        ])
        .unwrap();
        assert_eq!(options.connection.host.as_deref(), Some("127.0.0.1"));
        assert!(options.no_role_passwords);
        assert!(options.clean);
        assert!(options.if_exists);
    }

    #[test]
    fn tablespace_and_role_options_are_parsed() {
        let options = parse(&["--no-tablespaces", "--role=alice"]).unwrap();
        assert!(options.no_tablespaces);
        assert_eq!(options.connection.role.as_deref(), Some("alice"));
    }

    #[test]
    fn conflicting_and_incomplete_options_are_rejected() {
        assert!(parse(&["-r", "-t"]).is_err());
        assert!(parse(&["--if-exists"]).is_err());
        assert!(parse(&["--nope"]).is_err());
        assert!(parse(&["-p"]).is_err());
    }
}
